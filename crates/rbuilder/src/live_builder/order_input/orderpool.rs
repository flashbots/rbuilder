use super::{
    mempool_txs_detector::MempoolTxsDetector,
    order_sink::{OrderPoolCommand, OrderSender2OrderSink},
    replaceable_order_sink::ReplaceableOrderSink,
    ReplaceableOrderPoolCommand,
};
use ahash::HashMap;
use lru::LruCache;
use rbuilder_primitives::{BundleReplacementData, Order, OrderId};
use reth::providers::StateProviderBox;
use reth_primitives_traits::InMemorySize;
use std::{
    collections::VecDeque,
    num::NonZeroUsize,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::mpsc::{self};
use tracing::{error, trace};

const TIME_TO_KEEP_BUNDLE_CANCELLATIONS: Duration = Duration::from_secs(60);

/// Push to pull for OrderSink. Just poll the [`UnboundedReceiver`] to get the
/// orders.
///
/// [`UnboundedReceiver`]: mpsc::UnboundedReceiver
#[derive(Debug)]
pub struct OrdersForBlock {
    /// Receiver for new orders/cancellations via [`OrderPoolCommand`].
    pub new_order_sub: mpsc::UnboundedReceiver<OrderPoolCommand>,
}

impl OrdersForBlock {
    /// Create a new [`OrdersForBlock`], and return it and a corresponding
    /// [`OrderSender2OrderSink`]. Orders sent via this sink will be available
    /// on the returned [`OrdersForBlock`].
    ///
    /// The [`OrdersForBlock`] can be given to an order pull stage to receive
    /// orders for a specific block, allowing convenient testing.
    pub fn new_with_sink() -> (Self, OrderSender2OrderSink) {
        let (sink, sender) = OrderSender2OrderSink::new();
        (
            OrdersForBlock {
                new_order_sub: sender,
            },
            sink,
        )
    }
}

/// [`Order`]s for a specific block.
#[derive(Debug, Default, Clone)]
#[repr(transparent)]
struct BundleBlockStore {
    /// The stored orders
    bundles: Vec<Arc<Order>>,
}

/// A sink for [`ReplaceableOrderPoolCommand`] for a specific block. This sink
/// is stored in the [`OrderPool`], and used to notify tasks about new orders
/// and cancellations.
#[derive(Debug)]
struct SinkSubscription {
    sink: Box<dyn ReplaceableOrderSink>,
    block_number: u64,
}

/// Identifier for an [`OrderPool`] subscription, returned by
/// [`OrderPool::add_sink`]. May be passed to [`OrderPool::remove_sink`] to
/// cancel the subscription.
#[derive(Debug, Eq, Hash, PartialEq, Clone)]
pub struct OrderPoolSubscriptionId(u64);

/// Repository of ALL orders and cancellations that arrives us via
/// [`Self::process_commands`]. No simulation is done here.
/// The idea is that OrderPool is alive from the start of the universe and we
/// can ask for the events ([`Order`]s and [`BundleReplacementData`]) for a
/// particular block even if the orders arrived in the past.
///
/// Since by infra restrictions bundle cancellations don't have an associated
/// block, we store them for a while and assume they are valid for all in
/// progress sinks.
#[derive(Debug)]
pub struct OrderPool {
    mempool_txs: Vec<(Arc<Order>, Instant)>,
    /// Sum of measure_tx(order) for all mempool_txs
    mempool_txs_size: usize,
    /// cancelled bundle, cancellation arrival time
    bundle_cancellations: VecDeque<(BundleReplacementData, Instant)>,
    bundles_by_target_block: HashMap<u64, BundleBlockStore>,
    /// Bundles with block == None. Always returned and cleaned on head_updated.
    bundles_for_current_block: Vec<Arc<Order>>,
    known_orders: LruCache<(OrderId, u64), ()>,
    sinks: HashMap<OrderPoolSubscriptionId, SinkSubscription>,
    next_sink_id: u64,
    /// After this time a mempool tx is dropped.
    time_to_keep_mempool_txs: Duration,
    mempool_detector: Arc<MempoolTxsDetector>,
}

impl OrderPool {
    /// Instantiate a new OrderPool.
    pub fn new(
        time_to_keep_mempool_txs: Duration,
        mempool_detector: Arc<MempoolTxsDetector>,
    ) -> Self {
        OrderPool {
            mempool_txs: Vec::new(),
            bundles_by_target_block: HashMap::default(),
            bundles_for_current_block: Default::default(),
            known_orders: LruCache::new(NonZeroUsize::new(10_000).unwrap()),
            sinks: Default::default(),
            next_sink_id: 0,
            bundle_cancellations: Default::default(),
            time_to_keep_mempool_txs,
            mempool_txs_size: 0,
            mempool_detector,
        }
    }

    /// Process a set of [`ReplaceableOrderPoolCommand`].
    pub fn process_commands<I>(&mut self, commands: I)
    where
        I: IntoIterator<Item = ReplaceableOrderPoolCommand>,
    {
        commands.into_iter().for_each(|oc| self.process_command(oc));
    }

    fn process_order(&mut self, order: &Arc<Order>) {
        let target_block = order.target_block();
        let order_id = order.id();
        if self
            .known_orders
            .contains(&(order_id, target_block.unwrap_or_default()))
        {
            trace!(?order_id, "Order known, dropping");
            return;
        }
        trace!(?order_id, "Adding order");

        let target_block = match order.as_ref() {
            Order::Tx(..) => {
                self.mempool_txs.push((Arc::clone(order), Instant::now()));
                self.mempool_txs_size += Self::measure_tx(order);
                None
            }
            Order::Bundle(bundle) => {
                let target_block = bundle.block;
                match target_block {
                    Some(target_block) => {
                        let bundles_store = self
                            .bundles_by_target_block
                            .entry(target_block)
                            .or_default();
                        bundles_store.bundles.push(Arc::clone(order));
                    }
                    None => {
                        self.bundles_for_current_block.push(Arc::clone(order));
                    }
                };
                target_block
            }
        };
        self.known_orders
            .put((order.id(), target_block.unwrap_or_default()), ());
    }

    fn process_remove_bundle(&mut self, key: &BundleReplacementData) {
        self.bundle_cancellations.push_back((*key, Instant::now()));
    }

    fn process_command(&mut self, command: ReplaceableOrderPoolCommand) {
        match &command {
            ReplaceableOrderPoolCommand::Order(order) => self.process_order(order),
            ReplaceableOrderPoolCommand::CancelBundle(key) => self.process_remove_bundle(key),
        }
        let target_block = command.target_block();
        self.sinks.retain(|_, sub| {
            if !sub.sink.is_alive() {
                return false;
            }
            if target_block.is_none() || target_block == Some(sub.block_number) {
                let send_ok = match command.clone() {
                    ReplaceableOrderPoolCommand::Order(o) => sub.sink.insert_order(Arc::clone(&o)),
                    ReplaceableOrderPoolCommand::CancelBundle(replacement_data) => {
                        sub.sink.remove_bundle(replacement_data)
                    }
                };
                if !send_ok {
                    return false;
                }
            }
            true
        });
    }

    /// Adds a sink and pushes the current state for the block
    pub fn add_sink(
        &mut self,
        block_number: u64,
        mut sink: Box<dyn ReplaceableOrderSink>,
    ) -> OrderPoolSubscriptionId {
        for order in self.mempool_txs.iter().map(|(order, _)| Arc::clone(order)) {
            sink.insert_order(order);
        }
        for replacement_data in self.bundle_cancellations.iter().map(|(key, _)| key) {
            sink.remove_bundle(*replacement_data);
        }

        if let Some(bundle_store) = self.bundles_by_target_block.get(&block_number) {
            for order in bundle_store.bundles.iter() {
                sink.insert_order(Arc::clone(order));
            }
        }

        for bundle in &self.bundles_for_current_block {
            sink.insert_order(Arc::clone(bundle));
        }

        let res = OrderPoolSubscriptionId(self.next_sink_id);
        self.next_sink_id += 1;
        self.sinks
            .insert(res.clone(), SinkSubscription { sink, block_number });
        res
    }

    /// Removes the sink. If present returns it
    pub fn remove_sink(
        &mut self,
        id: &OrderPoolSubscriptionId,
    ) -> Option<Box<dyn ReplaceableOrderSink>> {
        self.sinks.remove(id).map(|s| s.sink)
    }

    /// Retains if order is young and nonces are valid.
    pub fn must_retain_order(
        inserted_time: &Instant,
        order: &Order,
        new_state: &StateProviderBox,
        time_to_keep_mempool_txs: &Duration,
    ) -> bool {
        if inserted_time.elapsed() > *time_to_keep_mempool_txs {
            return false;
        }
        for nonce in order.nonces() {
            if nonce.optional {
                continue;
            }
            let onchain_nonce = new_state
                .account_nonce(&nonce.address)
                .map_err(|e: reth_errors::ProviderError| error!("Failed to get a nonce: {}", e))
                .unwrap_or_default()
                .unwrap_or_default();
            if onchain_nonce > nonce.nonce {
                return false;
            }
        }
        true
    }

    /// Retains only the mempool txs for which `keep` returns true and updates `mempool_txs_size`
    /// and `mempool_detector` for the dropped ones.
    fn retain_mempool_txs<F>(&mut self, mut keep: F)
    where
        F: FnMut(&Instant, &Order) -> bool,
    {
        let mut removed_size = 0;
        let mut removed_hashes = Vec::new();
        self.mempool_txs.retain(|(order, inserted_time)| {
            let retain = keep(inserted_time, order);
            if !retain {
                removed_size += Self::measure_tx(order);
                if let Order::Tx(mempool_tx) = order.as_ref() {
                    removed_hashes.push(mempool_tx.tx_with_blobs.hash());
                }
            }
            retain
        });
        self.mempool_txs_size -= removed_size;
        for hash in removed_hashes {
            self.mempool_detector.remove_tx(hash);
        }
    }

    /// Drops the mempool txs whose age is above `time_to_keep_mempool_txs`.
    ///
    /// Unlike [`Self::head_updated`] it needs no state provider, so it can run on a timer even
    /// while no new header arrives (for example while the builder has no slot to build for).
    pub fn drop_expired_mempool_txs(&mut self) {
        let time_to_keep_mempool_txs = self.time_to_keep_mempool_txs;
        self.retain_mempool_txs(|inserted_time, _| {
            inserted_time.elapsed() <= time_to_keep_mempool_txs
        });
    }

    /// Should be called when last block is updated.
    /// It's slow but since it only happens at the start of the block it does now matter.
    /// It clears old txs from the mempool and old bundle_cancellations.
    pub fn head_updated(&mut self, new_block_number: u64, new_state: &StateProviderBox) {
        // remove from bundles by target block
        self.bundles_by_target_block
            .retain(|block_number, _| *block_number > new_block_number);
        self.bundles_for_current_block.clear();
        // remove mempool txs by nonce, time
        let time_to_keep_mempool_txs = self.time_to_keep_mempool_txs;
        self.retain_mempool_txs(|inserted_time, order| {
            Self::must_retain_order(inserted_time, order, new_state, &time_to_keep_mempool_txs)
        });
        //remove old bundle cancellations
        while let Some((_, oldest_time)) = self.bundle_cancellations.front() {
            if oldest_time.elapsed() < TIME_TO_KEEP_BUNDLE_CANCELLATIONS {
                break; // reached the new ones
            }
            self.bundle_cancellations.pop_front();
        }
    }

    /// Does NOT take in account cancellations
    pub fn content_count(&self) -> (usize, usize) {
        let tx_count = self.mempool_txs.len();
        let bundle_count = self
            .bundles_by_target_block
            .values()
            .map(|v| v.bundles.len())
            .sum();
        (tx_count, bundle_count)
    }

    pub fn mempool_txs_size(&self) -> usize {
        self.mempool_txs_size
    }

    pub fn measure_tx(order: &Order) -> usize {
        match order {
            Order::Tx(tx) => tx.size(),
            Order::Bundle(_) => {
                error!("measure_tx called on a bundle");
                0
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::test_utils::tx;
    use rbuilder_primitives::MempoolTx;

    fn add_mempool_tx(pool: &mut OrderPool, tx_hash: u64) -> Arc<Order> {
        let order: Arc<Order> = Arc::new(Order::Tx(MempoolTx::new(tx(tx_hash))));
        pool.process_order(&order);
        order
    }

    #[test]
    fn test_drop_expired_mempool_txs_keeps_fresh_txs() {
        let mut pool = OrderPool::new(Duration::from_secs(60), Arc::new(MempoolTxsDetector::new()));
        add_mempool_tx(&mut pool, 1);
        add_mempool_tx(&mut pool, 2);
        let size_before = pool.mempool_txs_size();

        pool.drop_expired_mempool_txs();

        assert_eq!(pool.content_count().0, 2);
        assert_eq!(pool.mempool_txs_size(), size_before);
    }

    #[test]
    fn test_drop_expired_mempool_txs_drops_only_expired_txs() {
        let mut pool = OrderPool::new(Duration::from_secs(60), Arc::new(MempoolTxsDetector::new()));
        add_mempool_tx(&mut pool, 1);
        let fresh_order = add_mempool_tx(&mut pool, 2);
        pool.mempool_txs[0].1 = Instant::now() - Duration::from_secs(120);

        pool.drop_expired_mempool_txs();

        assert_eq!(pool.content_count().0, 1);
        assert_eq!(pool.mempool_txs.len(), 1);
        assert_eq!(pool.mempool_txs[0].0.id(), fresh_order.id());
        assert_eq!(
            pool.mempool_txs_size(),
            OrderPool::measure_tx(fresh_order.as_ref())
        );
    }

    #[test]
    fn test_drop_expired_mempool_txs_removes_expired_tx_from_mempool_detector() {
        let detector = Arc::new(MempoolTxsDetector::new());
        let mut pool = OrderPool::new(Duration::from_secs(60), detector.clone());
        let tx_with_blobs = tx(7);
        detector.add_tx(tx_with_blobs.hash());
        pool.process_order(&Arc::new(Order::Tx(MempoolTx::new(tx_with_blobs.clone()))));
        pool.mempool_txs[0].1 = Instant::now() - Duration::from_secs(120);

        pool.drop_expired_mempool_txs();

        assert!(pool.mempool_txs.is_empty());
        assert_eq!(pool.mempool_txs_size(), 0);
        assert!(!detector.is_mempool(&tx_with_blobs));
    }
}
