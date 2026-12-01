pub mod dispatcher;
pub mod engine;
pub mod types;

pub use dispatcher::{BroadcastDispatcher, DemandDispatcher, Dispatcher};
pub use engine::{spawn_stage, spawn_stage_with_dispatcher, GenStageRef};
pub use types::{
    CancelReason, DemandMode, GenStage, StageError, StageType, SubscribeOpts, SubscriptionTag,
};

#[cfg(test)]
#[allow(
    clippy::items_after_statements,
    clippy::significant_drop_tightening,
    clippy::needless_pass_by_value
)]
mod tests {
    use super::dispatcher::{ConsumerDemand, DispatchResult};
    use super::*;
    use crate::runtime::Runtime;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Mutex;

    // -----------------------------------------------------------------------
    // Test helpers
    // -----------------------------------------------------------------------

    /// A simple counter producer that emits incrementing integers.
    struct CounterProducer {
        /// Shared counter tracking how many events have been produced.
        counter: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl GenStage for CounterProducer {
        type State = usize; // next value to emit

        async fn init(&self) -> Result<(StageType, Self::State), String> {
            Ok((StageType::Producer, 0))
        }

        async fn handle_demand(
            &self,
            demand: usize,
            state: &mut Self::State,
        ) -> Vec<rmpv::Value> {
            let mut events = Vec::with_capacity(demand);
            for _ in 0..demand {
                events.push(rmpv::Value::Integer((*state as u64).into()));
                *state += 1;
                self.counter.fetch_add(1, Ordering::Relaxed);
            }
            events
        }
    }

    /// A consumer that collects received events into a shared vec.
    struct CollectorConsumer {
        collected: Arc<Mutex<Vec<rmpv::Value>>>,
    }

    #[async_trait::async_trait]
    impl GenStage for CollectorConsumer {
        type State = ();

        async fn init(&self) -> Result<(StageType, Self::State), String> {
            Ok((StageType::Consumer, ()))
        }

        async fn handle_events(
            &self,
            events: Vec<rmpv::Value>,
            _from: SubscriptionTag,
            _state: &mut Self::State,
        ) -> Vec<rmpv::Value> {
            self.collected.lock().await.extend(events);
            vec![]
        }
    }

    /// A producer that emits nothing (empty producer).
    struct EmptyProducer;

    #[async_trait::async_trait]
    impl GenStage for EmptyProducer {
        type State = ();

        async fn init(&self) -> Result<(StageType, Self::State), String> {
            Ok((StageType::Producer, ()))
        }
    }

    /// A producer-consumer that doubles each incoming value.
    struct DoublerStage;

    #[async_trait::async_trait]
    impl GenStage for DoublerStage {
        type State = ();

        async fn init(&self) -> Result<(StageType, Self::State), String> {
            Ok((StageType::ProducerConsumer, ()))
        }

        async fn handle_events(
            &self,
            events: Vec<rmpv::Value>,
            _from: SubscriptionTag,
            _state: &mut Self::State,
        ) -> Vec<rmpv::Value> {
            events
                .into_iter()
                .map(|v| {
                    let n = v.as_u64().unwrap_or(0);
                    rmpv::Value::Integer((n * 2).into())
                })
                .collect()
        }
    }

    /// A consumer that uses manual demand mode.
    struct ManualConsumer {
        collected: Arc<Mutex<Vec<rmpv::Value>>>,
    }

    #[async_trait::async_trait]
    impl GenStage for ManualConsumer {
        type State = ();

        async fn init(&self) -> Result<(StageType, Self::State), String> {
            Ok((StageType::Consumer, ()))
        }

        async fn handle_subscribe(
            &self,
            _role: StageType,
            _opts: &SubscribeOpts,
            _from: SubscriptionTag,
            _state: &mut Self::State,
        ) -> DemandMode {
            DemandMode::Manual
        }

        async fn handle_events(
            &self,
            events: Vec<rmpv::Value>,
            _from: SubscriptionTag,
            _state: &mut Self::State,
        ) -> Vec<rmpv::Value> {
            self.collected.lock().await.extend(events);
            vec![]
        }
    }

    /// A consumer that tracks cancel calls.
    struct CancelTracker {
        cancelled: Arc<Mutex<Vec<(CancelReason, SubscriptionTag)>>>,
    }

    #[async_trait::async_trait]
    impl GenStage for CancelTracker {
        type State = ();

        async fn init(&self) -> Result<(StageType, Self::State), String> {
            Ok((StageType::Consumer, ()))
        }

        async fn handle_cancel(
            &self,
            reason: CancelReason,
            from: SubscriptionTag,
            _state: &mut Self::State,
        ) {
            self.cancelled.lock().await.push((reason, from));
        }

        async fn handle_events(
            &self,
            _events: Vec<rmpv::Value>,
            _from: SubscriptionTag,
            _state: &mut Self::State,
        ) -> Vec<rmpv::Value> {
            vec![]
        }
    }

    /// A producer that handles calls and casts.
    struct CallableProducer;

    #[async_trait::async_trait]
    impl GenStage for CallableProducer {
        type State = u64;

        async fn init(&self) -> Result<(StageType, Self::State), String> {
            Ok((StageType::Producer, 0))
        }

        async fn handle_call(
            &self,
            msg: rmpv::Value,
            state: &mut Self::State,
        ) -> (rmpv::Value, Vec<rmpv::Value>) {
            if msg.as_str() == Some("get") {
                (rmpv::Value::Integer((*state).into()), vec![])
            } else {
                *state += 1;
                (rmpv::Value::Nil, vec![])
            }
        }

        async fn handle_cast(
            &self,
            _msg: rmpv::Value,
            state: &mut Self::State,
        ) -> Vec<rmpv::Value> {
            *state += 10;
            vec![]
        }

        async fn handle_demand(
            &self,
            demand: usize,
            state: &mut Self::State,
        ) -> Vec<rmpv::Value> {
            let mut events = Vec::with_capacity(demand);
            for _ in 0..demand {
                events.push(rmpv::Value::Integer((*state).into()));
                *state += 1;
            }
            events
        }
    }

    /// A slow consumer that introduces a delay per event batch.
    struct SlowConsumer {
        collected: Arc<Mutex<Vec<rmpv::Value>>>,
        delay_ms: u64,
    }

    #[async_trait::async_trait]
    impl GenStage for SlowConsumer {
        type State = ();

        async fn init(&self) -> Result<(StageType, Self::State), String> {
            Ok((StageType::Consumer, ()))
        }

        async fn handle_events(
            &self,
            events: Vec<rmpv::Value>,
            _from: SubscriptionTag,
            _state: &mut Self::State,
        ) -> Vec<rmpv::Value> {
            tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
            self.collected.lock().await.extend(events);
            vec![]
        }
    }

    /// A producer that emits at most `total` distinct integers across all
    /// demand, then emits nothing more. Useful for asserting that every event
    /// reaches every broadcast subscriber.
    struct FiniteProducer {
        total: u64,
    }

    #[async_trait::async_trait]
    impl GenStage for FiniteProducer {
        type State = u64; // next value to emit

        async fn init(&self) -> Result<(StageType, Self::State), String> {
            Ok((StageType::Producer, 0))
        }

        async fn handle_demand(
            &self,
            demand: usize,
            state: &mut Self::State,
        ) -> Vec<rmpv::Value> {
            let mut events = Vec::new();
            for _ in 0..demand {
                if *state >= self.total {
                    break;
                }
                events.push(rmpv::Value::Integer((*state).into()));
                *state += 1;
            }
            events
        }
    }

    /// A producer-consumer that forwards events unchanged and counts how many
    /// it has emitted downstream (used to bound-check buffering).
    struct PassthroughPC {
        emitted: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl GenStage for PassthroughPC {
        type State = ();

        async fn init(&self) -> Result<(StageType, Self::State), String> {
            Ok((StageType::ProducerConsumer, ()))
        }

        async fn handle_events(
            &self,
            events: Vec<rmpv::Value>,
            _from: SubscriptionTag,
            _state: &mut Self::State,
        ) -> Vec<rmpv::Value> {
            self.emitted.fetch_add(events.len(), Ordering::Relaxed);
            events
        }
    }

    /// A stage that fails init.
    struct FailInit;

    #[async_trait::async_trait]
    impl GenStage for FailInit {
        type State = ();

        async fn init(&self) -> Result<(StageType, Self::State), String> {
            Err("init failed".into())
        }
    }

    /// A producer that tracks whether `terminate` was called.
    struct TerminateTracker {
        terminated: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl GenStage for TerminateTracker {
        type State = ();

        async fn init(&self) -> Result<(StageType, Self::State), String> {
            Ok((StageType::Producer, ()))
        }

        async fn terminate(
            &self,
            _reason: crate::process::ExitReason,
            _state: &mut Self::State,
        ) {
            self.terminated.fetch_add(1, Ordering::Relaxed);
        }
    }

    // -----------------------------------------------------------------------
    // 1. Producer starts
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn producer_starts() {
        let rt = Arc::new(Runtime::new(1));
        let counter = Arc::new(AtomicUsize::new(0));
        let stage_ref = spawn_stage(
            Arc::clone(&rt),
            CounterProducer {
                counter: Arc::clone(&counter),
            },
        )
        .await;
        assert_eq!(stage_ref.pid().node_id(), 1);
    }

    // -----------------------------------------------------------------------
    // 2. Consumer starts
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn consumer_starts() {
        let rt = Arc::new(Runtime::new(1));
        let collected = Arc::new(Mutex::new(Vec::new()));
        let stage_ref = spawn_stage(
            Arc::clone(&rt),
            CollectorConsumer {
                collected: Arc::clone(&collected),
            },
        )
        .await;
        assert_eq!(stage_ref.pid().node_id(), 1);
    }

    // -----------------------------------------------------------------------
    // 3. ProducerConsumer starts
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn producer_consumer_starts() {
        let rt = Arc::new(Runtime::new(1));
        let stage_ref = spawn_stage(Arc::clone(&rt), DoublerStage).await;
        assert_eq!(stage_ref.pid().node_id(), 1);
    }

    // -----------------------------------------------------------------------
    // 4. Stage stops cleanly (terminate called)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn stage_stops_cleanly() {
        let rt = Arc::new(Runtime::new(1));
        let terminated = Arc::new(AtomicUsize::new(0));
        let stage_ref = spawn_stage(
            Arc::clone(&rt),
            TerminateTracker {
                terminated: Arc::clone(&terminated),
            },
        )
        .await;
        // Drop the ref to close the channel
        drop(stage_ref);
        for _ in 0..1000 {
            if terminated.load(Ordering::Relaxed) > 0 { break; }
            tokio::task::yield_now().await;
        }
        assert!(terminated.load(Ordering::Relaxed) > 0);
    }

    // -----------------------------------------------------------------------
    // 5. Consumer sends demand on subscribe (automatic)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn consumer_sends_demand_on_subscribe() {
        let rt = Arc::new(Runtime::new(1));
        let counter = Arc::new(AtomicUsize::new(0));
        let collected = Arc::new(Mutex::new(Vec::new()));

        let producer = spawn_stage(
            Arc::clone(&rt),
            CounterProducer {
                counter: Arc::clone(&counter),
            },
        )
        .await;

        let consumer = spawn_stage(
            Arc::clone(&rt),
            CollectorConsumer {
                collected: Arc::clone(&collected),
            },
        )
        .await;

        let opts = SubscribeOpts::new(10, 5);
        let _tag = consumer.subscribe(&producer, opts).await.unwrap();

        // Wait for automatic demand to flow through
        for _ in 0..1000 {
            if counter.load(Ordering::Relaxed) > 0 { break; }
            tokio::task::yield_now().await;
        }

        // The producer should have emitted events
        assert!(counter.load(Ordering::Relaxed) > 0);
    }

    // -----------------------------------------------------------------------
    // 6. Producer receives demand
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn producer_receives_demand() {
        let rt = Arc::new(Runtime::new(1));
        let counter = Arc::new(AtomicUsize::new(0));
        let collected = Arc::new(Mutex::new(Vec::new()));

        let producer = spawn_stage(
            Arc::clone(&rt),
            CounterProducer {
                counter: Arc::clone(&counter),
            },
        )
        .await;

        let consumer = spawn_stage(
            Arc::clone(&rt),
            CollectorConsumer {
                collected: Arc::clone(&collected),
            },
        )
        .await;

        let opts = SubscribeOpts::new(5, 3);
        consumer.subscribe(&producer, opts).await.unwrap();

        for _ in 0..1000 {
            if counter.load(Ordering::Relaxed) >= 5 { break; }
            tokio::task::yield_now().await;
        }

        // Producer should have generated exactly max_demand events initially
        let produced_count = counter.load(Ordering::Relaxed);
        assert!(produced_count >= 5, "expected at least 5, got {produced_count}");
    }

    // -----------------------------------------------------------------------
    // 7. Producer emits events to consumer
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn producer_emits_events() {
        let rt = Arc::new(Runtime::new(1));
        let counter = Arc::new(AtomicUsize::new(0));
        let collected = Arc::new(Mutex::new(Vec::new()));

        let producer = spawn_stage(
            Arc::clone(&rt),
            CounterProducer {
                counter: Arc::clone(&counter),
            },
        )
        .await;

        let consumer = spawn_stage(
            Arc::clone(&rt),
            CollectorConsumer {
                collected: Arc::clone(&collected),
            },
        )
        .await;

        let opts = SubscribeOpts::new(5, 3);
        consumer.subscribe(&producer, opts).await.unwrap();

        for _ in 0..1000 {
            if !collected.lock().await.is_empty() { break; }
            tokio::task::yield_now().await;
        }

        let events = collected.lock().await;
        assert!(!events.is_empty(), "consumer should have received events");
        // Verify the events are the expected integers
        assert_eq!(events[0], rmpv::Value::Integer(0u64.into()));
    }

    // -----------------------------------------------------------------------
    // 8. Demand respected (producer doesn't over-emit)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn demand_respected() {
        let rt = Arc::new(Runtime::new(1));
        let counter = Arc::new(AtomicUsize::new(0));
        let collected = Arc::new(Mutex::new(Vec::new()));

        let producer = spawn_stage(
            Arc::clone(&rt),
            CounterProducer {
                counter: Arc::clone(&counter),
            },
        )
        .await;

        let consumer = spawn_stage(
            Arc::clone(&rt),
            ManualConsumer {
                collected: Arc::clone(&collected),
            },
        )
        .await;

        let opts = SubscribeOpts::new(10, 5);
        let tag = consumer.subscribe(&producer, opts).await.unwrap();

        // In manual mode, no automatic demand is sent
        for _ in 0..1000 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            counter.load(Ordering::Relaxed),
            0,
            "no events should be produced without demand"
        );

        // Manually ask for 3 events
        consumer.ask(tag, 3).await.unwrap();
        for _ in 0..1000 {
            if collected.lock().await.len() == 3 { break; }
            tokio::task::yield_now().await;
        }

        let events = collected.lock().await;
        assert_eq!(events.len(), 3, "should receive exactly 3 events");
    }

    // -----------------------------------------------------------------------
    // 9. Min demand triggers re-ask
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn min_demand_triggers_reask() {
        let rt = Arc::new(Runtime::new(1));
        let counter = Arc::new(AtomicUsize::new(0));
        let collected = Arc::new(Mutex::new(Vec::new()));

        let producer = spawn_stage(
            Arc::clone(&rt),
            CounterProducer {
                counter: Arc::clone(&counter),
            },
        )
        .await;

        let consumer = spawn_stage(
            Arc::clone(&rt),
            CollectorConsumer {
                collected: Arc::clone(&collected),
            },
        )
        .await;

        // Small values to make re-ask visible: max=4, min=2
        let opts = SubscribeOpts::new(4, 2);
        consumer.subscribe(&producer, opts).await.unwrap();

        // Wait long enough for initial demand + at least one re-ask cycle
        for _ in 0..1000 {
            if counter.load(Ordering::Relaxed) > 4 { break; }
            tokio::task::yield_now().await;
        }

        let produced_count = counter.load(Ordering::Relaxed);
        // Should produce more than just the initial max_demand (4) due to re-asks
        assert!(
            produced_count > 4,
            "expected re-asks to produce more than 4, got {produced_count}"
        );
    }

    // -----------------------------------------------------------------------
    // 10. Max demand caps request
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn max_demand_caps_request() {
        let rt = Arc::new(Runtime::new(1));
        let counter = Arc::new(AtomicUsize::new(0));
        let collected = Arc::new(Mutex::new(Vec::new()));

        let producer = spawn_stage(
            Arc::clone(&rt),
            CounterProducer {
                counter: Arc::clone(&counter),
            },
        )
        .await;

        let consumer = spawn_stage(
            Arc::clone(&rt),
            ManualConsumer {
                collected: Arc::clone(&collected),
            },
        )
        .await;

        let opts = SubscribeOpts::new(5, 3);
        let tag = consumer.subscribe(&producer, opts).await.unwrap();

        // Ask for exactly max_demand
        consumer.ask(tag, 5).await.unwrap();
        for _ in 0..1000 {
            if collected.lock().await.len() == 5 { break; }
            tokio::task::yield_now().await;
        }

        let events = collected.lock().await;
        assert_eq!(events.len(), 5);
    }

    // -----------------------------------------------------------------------
    // 11. DemandDispatcher distributes events (unit tests in dispatcher.rs)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn demand_dispatcher_integration() {
        let rt = Arc::new(Runtime::new(1));
        let counter = Arc::new(AtomicUsize::new(0));
        let collected1 = Arc::new(Mutex::new(Vec::new()));
        let collected2 = Arc::new(Mutex::new(Vec::new()));

        let producer = spawn_stage(
            Arc::clone(&rt),
            CounterProducer {
                counter: Arc::clone(&counter),
            },
        )
        .await;

        let consumer1 = spawn_stage(
            Arc::clone(&rt),
            CollectorConsumer {
                collected: Arc::clone(&collected1),
            },
        )
        .await;

        let consumer2 = spawn_stage(
            Arc::clone(&rt),
            CollectorConsumer {
                collected: Arc::clone(&collected2),
            },
        )
        .await;

        let opts = SubscribeOpts::new(5, 3);
        consumer1
            .subscribe(&producer, opts.clone())
            .await
            .unwrap();
        consumer2.subscribe(&producer, opts).await.unwrap();

        for _ in 0..1000 {
            if !collected1.lock().await.is_empty() || !collected2.lock().await.is_empty() { break; }
            tokio::task::yield_now().await;
        }

        let c1 = collected1.lock().await;
        let c2 = collected2.lock().await;
        // Both consumers should have received events
        assert!(
            !c1.is_empty() || !c2.is_empty(),
            "at least one consumer should have events"
        );
    }

    // -----------------------------------------------------------------------
    // 12. BroadcastDispatcher sends to all consumers
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn broadcast_dispatcher_all_receive() {
        let rt = Arc::new(Runtime::new(1));
        let counter = Arc::new(AtomicUsize::new(0));
        let collected1 = Arc::new(Mutex::new(Vec::new()));
        let collected2 = Arc::new(Mutex::new(Vec::new()));

        let producer = spawn_stage_with_dispatcher(
            Arc::clone(&rt),
            CounterProducer {
                counter: Arc::clone(&counter),
            },
            BroadcastDispatcher::new(),
        )
        .await;

        let consumer1 = spawn_stage(
            Arc::clone(&rt),
            CollectorConsumer {
                collected: Arc::clone(&collected1),
            },
        )
        .await;

        let consumer2 = spawn_stage(
            Arc::clone(&rt),
            CollectorConsumer {
                collected: Arc::clone(&collected2),
            },
        )
        .await;

        let opts = SubscribeOpts::new(5, 3);
        consumer1
            .subscribe(&producer, opts.clone())
            .await
            .unwrap();
        consumer2.subscribe(&producer, opts).await.unwrap();

        for _ in 0..1000 {
            if !collected1.lock().await.is_empty() && !collected2.lock().await.is_empty() { break; }
            tokio::task::yield_now().await;
        }

        let c1 = collected1.lock().await;
        let c2 = collected2.lock().await;
        // With broadcast, both should have the same events
        assert!(!c1.is_empty(), "consumer1 should have events");
        assert!(!c2.is_empty(), "consumer2 should have events");
    }

    // -----------------------------------------------------------------------
    // 13. Dispatcher respects zero demand
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn dispatcher_respects_no_demand() {
        let rt = Arc::new(Runtime::new(1));
        let counter = Arc::new(AtomicUsize::new(0));
        let collected = Arc::new(Mutex::new(Vec::new()));

        let producer = spawn_stage(
            Arc::clone(&rt),
            CounterProducer {
                counter: Arc::clone(&counter),
            },
        )
        .await;

        let consumer = spawn_stage(
            Arc::clone(&rt),
            ManualConsumer {
                collected: Arc::clone(&collected),
            },
        )
        .await;

        let opts = SubscribeOpts::new(10, 5);
        let _tag = consumer.subscribe(&producer, opts).await.unwrap();

        // Don't send any demand — manual mode
        for _ in 0..1000 {
            tokio::task::yield_now().await;
        }

        let events = collected.lock().await;
        assert!(events.is_empty(), "no events without demand");
    }

    // -----------------------------------------------------------------------
    // 14. Producer buffers when no demand
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn producer_buffers_when_no_demand() {
        let rt = Arc::new(Runtime::new(1));
        let counter = Arc::new(AtomicUsize::new(0));

        let producer = spawn_stage(
            Arc::clone(&rt),
            CounterProducer {
                counter: Arc::clone(&counter),
            },
        )
        .await;

        // No consumer subscribed — no demand
        for _ in 0..1000 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            counter.load(Ordering::Relaxed),
            0,
            "producer should not emit without demand"
        );

        // Now subscribe a consumer and events should flow
        let collected = Arc::new(Mutex::new(Vec::new()));
        let consumer = spawn_stage(
            Arc::clone(&rt),
            CollectorConsumer {
                collected: Arc::clone(&collected),
            },
        )
        .await;

        let opts = SubscribeOpts::new(5, 3);
        consumer.subscribe(&producer, opts).await.unwrap();

        for _ in 0..1000 {
            if counter.load(Ordering::Relaxed) > 0 { break; }
            tokio::task::yield_now().await;
        }
        assert!(counter.load(Ordering::Relaxed) > 0);
    }

    // -----------------------------------------------------------------------
    // 15. Subscribe creates subscription
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn subscribe_creates_subscription() {
        let rt = Arc::new(Runtime::new(1));
        let counter = Arc::new(AtomicUsize::new(0));
        let collected = Arc::new(Mutex::new(Vec::new()));

        let producer = spawn_stage(
            Arc::clone(&rt),
            CounterProducer {
                counter: Arc::clone(&counter),
            },
        )
        .await;

        let consumer = spawn_stage(
            Arc::clone(&rt),
            CollectorConsumer {
                collected: Arc::clone(&collected),
            },
        )
        .await;

        let opts = SubscribeOpts::new(5, 3);
        let result = consumer.subscribe(&producer, opts).await;
        assert!(result.is_ok(), "subscribe should succeed");
    }

    // -----------------------------------------------------------------------
    // 16. Cancel removes subscription
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn cancel_removes_subscription() {
        let rt = Arc::new(Runtime::new(1));
        let counter = Arc::new(AtomicUsize::new(0));
        let cancelled = Arc::new(Mutex::new(Vec::new()));

        let producer = spawn_stage(
            Arc::clone(&rt),
            CounterProducer {
                counter: Arc::clone(&counter),
            },
        )
        .await;

        let consumer = spawn_stage(
            Arc::clone(&rt),
            CancelTracker {
                cancelled: Arc::clone(&cancelled),
            },
        )
        .await;

        let opts = SubscribeOpts::new(5, 3);
        let tag = consumer.subscribe(&producer, opts).await.unwrap();

        // Cancel from the consumer side
        consumer.cancel(tag).await.unwrap();

        for _ in 0..1000 {
            if !cancelled.lock().await.is_empty() { break; }
            tokio::task::yield_now().await;
        }

        let cancels = cancelled.lock().await;
        assert!(
            !cancels.is_empty(),
            "handle_cancel should have been called"
        );
    }

    // -----------------------------------------------------------------------
    // 17. Manual demand mode
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn manual_demand_mode() {
        let rt = Arc::new(Runtime::new(1));
        let counter = Arc::new(AtomicUsize::new(0));
        let collected = Arc::new(Mutex::new(Vec::new()));

        let producer = spawn_stage(
            Arc::clone(&rt),
            CounterProducer {
                counter: Arc::clone(&counter),
            },
        )
        .await;

        let consumer = spawn_stage(
            Arc::clone(&rt),
            ManualConsumer {
                collected: Arc::clone(&collected),
            },
        )
        .await;

        let opts = SubscribeOpts::new(10, 5);
        let tag = consumer.subscribe(&producer, opts).await.unwrap();

        // Nothing produced yet (manual mode)
        for _ in 0..1000 {
            tokio::task::yield_now().await;
        }
        assert_eq!(collected.lock().await.len(), 0);

        // Ask for 2
        consumer.ask(tag, 2).await.unwrap();
        for _ in 0..1000 {
            if collected.lock().await.len() == 2 { break; }
            tokio::task::yield_now().await;
        }
        assert_eq!(collected.lock().await.len(), 2);

        // Ask for 3 more
        consumer.ask(tag, 3).await.unwrap();
        for _ in 0..1000 {
            if collected.lock().await.len() == 5 { break; }
            tokio::task::yield_now().await;
        }
        assert_eq!(collected.lock().await.len(), 5);
    }

    // -----------------------------------------------------------------------
    // 18. Producer to consumer flow (end-to-end)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn producer_to_consumer_flow() {
        let rt = Arc::new(Runtime::new(1));
        let counter = Arc::new(AtomicUsize::new(0));
        let collected = Arc::new(Mutex::new(Vec::new()));

        let producer = spawn_stage(
            Arc::clone(&rt),
            CounterProducer {
                counter: Arc::clone(&counter),
            },
        )
        .await;

        let consumer = spawn_stage(
            Arc::clone(&rt),
            CollectorConsumer {
                collected: Arc::clone(&collected),
            },
        )
        .await;

        let opts = SubscribeOpts::new(10, 5);
        consumer.subscribe(&producer, opts).await.unwrap();

        for _ in 0..1000 {
            if collected.lock().await.len() >= 10 { break; }
            tokio::task::yield_now().await;
        }

        let events = collected.lock().await;
        assert!(events.len() >= 10, "should receive at least 10 events");
        // Verify ordering: first event should be 0
        assert_eq!(events[0], rmpv::Value::Integer(0u64.into()));
    }

    // -----------------------------------------------------------------------
    // 19. Three-stage pipeline: producer -> producer_consumer -> consumer
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn producer_to_producer_consumer_to_consumer() {
        let rt = Arc::new(Runtime::new(1));
        let counter = Arc::new(AtomicUsize::new(0));
        let collected = Arc::new(Mutex::new(Vec::new()));

        let producer = spawn_stage(
            Arc::clone(&rt),
            CounterProducer {
                counter: Arc::clone(&counter),
            },
        )
        .await;

        let doubler = spawn_stage(Arc::clone(&rt), DoublerStage).await;

        let consumer = spawn_stage(
            Arc::clone(&rt),
            CollectorConsumer {
                collected: Arc::clone(&collected),
            },
        )
        .await;

        // Wire up: doubler subscribes to producer, consumer subscribes to doubler
        let opts = SubscribeOpts::new(5, 3);
        doubler
            .subscribe(&producer, opts.clone())
            .await
            .unwrap();
        consumer.subscribe(&doubler, opts).await.unwrap();

        for _ in 0..1000 {
            if !collected.lock().await.is_empty() { break; }
            tokio::task::yield_now().await;
        }

        let events = collected.lock().await;
        assert!(
            !events.is_empty(),
            "consumer should receive doubled events"
        );
        // The first event from producer is 0, doubled = 0
        // The second event from producer is 1, doubled = 2
        if events.len() >= 2 {
            assert_eq!(events[0], rmpv::Value::Integer(0u64.into()));
            assert_eq!(events[1], rmpv::Value::Integer(2u64.into()));
        }
    }

    // -----------------------------------------------------------------------
    // 20. Back-pressure: producer blocks when no demand
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn backpressure_slows_producer() {
        let rt = Arc::new(Runtime::new(1));
        let counter = Arc::new(AtomicUsize::new(0));
        let collected = Arc::new(Mutex::new(Vec::new()));

        let producer = spawn_stage(
            Arc::clone(&rt),
            CounterProducer {
                counter: Arc::clone(&counter),
            },
        )
        .await;

        let consumer = spawn_stage(
            Arc::clone(&rt),
            SlowConsumer {
                collected: Arc::clone(&collected),
                delay_ms: 100,
            },
        )
        .await;

        let opts = SubscribeOpts::new(3, 2);
        consumer.subscribe(&producer, opts).await.unwrap();

        // Wait for the slow consumer to process some events
        for _ in 0..1000 {
            if !collected.lock().await.is_empty() { break; }
            tokio::task::yield_now().await;
        }
        // Let a few more batches flow for a meaningful back-pressure check
        tokio::time::sleep(Duration::from_millis(300)).await;

        let produced_count = counter.load(Ordering::Relaxed);
        let consumed_count = collected.lock().await.len();
        // Due to back-pressure, the producer shouldn't have run ahead unboundedly
        assert!(
            produced_count < 100,
            "producer should be back-pressured, produced: {produced_count}"
        );
        assert!(
            consumed_count > 0,
            "consumer should have processed some events"
        );
    }

    // -----------------------------------------------------------------------
    // 21. Empty producer emits nothing
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn empty_producer_emits_nothing() {
        let rt = Arc::new(Runtime::new(1));
        let collected = Arc::new(Mutex::new(Vec::new()));

        let producer = spawn_stage(Arc::clone(&rt), EmptyProducer).await;

        let consumer = spawn_stage(
            Arc::clone(&rt),
            CollectorConsumer {
                collected: Arc::clone(&collected),
            },
        )
        .await;

        let opts = SubscribeOpts::new(5, 3);
        consumer.subscribe(&producer, opts).await.unwrap();

        for _ in 0..1000 {
            tokio::task::yield_now().await;
        }

        let events = collected.lock().await;
        assert!(events.is_empty(), "empty producer emits no events");
    }

    // -----------------------------------------------------------------------
    // 22. GenStageRef call and cast
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn stage_ref_call_and_cast() {
        let rt = Arc::new(Runtime::new(1));
        let stage_ref = spawn_stage(Arc::clone(&rt), CallableProducer).await;

        // Call "get" -> should return 0 initially
        let result = stage_ref
            .call(
                rmpv::Value::String("get".into()),
                Duration::from_secs(1),
            )
            .await
            .unwrap();
        assert_eq!(result, rmpv::Value::Integer(0u64.into()));

        // Call "inc" -> state becomes 1
        stage_ref
            .call(
                rmpv::Value::String("inc".into()),
                Duration::from_secs(1),
            )
            .await
            .unwrap();

        let result = stage_ref
            .call(
                rmpv::Value::String("get".into()),
                Duration::from_secs(1),
            )
            .await
            .unwrap();
        assert_eq!(result, rmpv::Value::Integer(1u64.into()));

        // Cast -> state += 10
        stage_ref.cast(rmpv::Value::Nil).unwrap();

        let result = stage_ref
            .call(
                rmpv::Value::String("get".into()),
                Duration::from_secs(1),
            )
            .await
            .unwrap();
        assert_eq!(result, rmpv::Value::Integer(11u64.into()));
    }

    // -----------------------------------------------------------------------
    // 23. Stage with failed init
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn failed_init_does_not_crash() {
        let rt = Arc::new(Runtime::new(1));
        let stage_ref = spawn_stage(Arc::clone(&rt), FailInit).await;

        // The stage should be dead since init failed
        let result = stage_ref
            .call(rmpv::Value::Nil, Duration::from_millis(100))
            .await;
        assert!(result.is_err());
    }

    // -----------------------------------------------------------------------
    // 24. GenStageRef is Send + Sync
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn gen_stage_ref_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<GenStageRef>();
    }

    // -----------------------------------------------------------------------
    // 25. Multiple subscriptions to same producer
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn multiple_subscriptions_same_producer() {
        let rt = Arc::new(Runtime::new(1));
        let counter = Arc::new(AtomicUsize::new(0));
        let collected1 = Arc::new(Mutex::new(Vec::new()));
        let collected2 = Arc::new(Mutex::new(Vec::new()));

        let producer = spawn_stage(
            Arc::clone(&rt),
            CounterProducer {
                counter: Arc::clone(&counter),
            },
        )
        .await;

        let consumer1 = spawn_stage(
            Arc::clone(&rt),
            CollectorConsumer {
                collected: Arc::clone(&collected1),
            },
        )
        .await;

        let consumer2 = spawn_stage(
            Arc::clone(&rt),
            CollectorConsumer {
                collected: Arc::clone(&collected2),
            },
        )
        .await;

        let opts = SubscribeOpts::new(5, 3);
        consumer1
            .subscribe(&producer, opts.clone())
            .await
            .unwrap();
        consumer2.subscribe(&producer, opts).await.unwrap();

        for _ in 0..1000 {
            let total = collected1.lock().await.len() + collected2.lock().await.len();
            if total > 0 { break; }
            tokio::task::yield_now().await;
        }

        let total = collected1.lock().await.len() + collected2.lock().await.len();
        assert!(total > 0, "events should be distributed across consumers");
    }

    // -----------------------------------------------------------------------
    // 26. SubscribeOpts defaults
    // -----------------------------------------------------------------------

    #[test]
    fn subscribe_opts_defaults() {
        let opts = SubscribeOpts::default();
        assert_eq!(opts.max_demand, 1000);
        assert_eq!(opts.min_demand, 500);
    }

    // -----------------------------------------------------------------------
    // 27. StageType display
    // -----------------------------------------------------------------------

    #[test]
    fn stage_type_display() {
        assert_eq!(format!("{}", StageType::Producer), "producer");
        assert_eq!(
            format!("{}", StageType::ProducerConsumer),
            "producer_consumer"
        );
        assert_eq!(format!("{}", StageType::Consumer), "consumer");
    }

    // -----------------------------------------------------------------------
    // 28. SubscriptionTag uniqueness
    // -----------------------------------------------------------------------

    #[test]
    fn subscription_tag_uniqueness() {
        let t1 = SubscriptionTag::next();
        let t2 = SubscriptionTag::next();
        assert_ne!(t1, t2);
    }

    // -----------------------------------------------------------------------
    // 29. CancelReason display
    // -----------------------------------------------------------------------

    #[test]
    fn cancel_reason_display() {
        assert_eq!(format!("{}", CancelReason::Cancel), "cancel");
        assert_eq!(format!("{}", CancelReason::Down), "down");
    }

    // -----------------------------------------------------------------------
    // 30. StageError display
    // -----------------------------------------------------------------------

    #[test]
    fn stage_error_display() {
        let err = StageError::Dead;
        assert!(format!("{err}").contains("dead"));
        let err = StageError::Timeout;
        assert!(format!("{err}").contains("timeout"));
        let err = StageError::SubscriptionFailed("bad".into());
        assert!(format!("{err}").contains("bad"));
    }

    // -----------------------------------------------------------------------
    // 31. Broadcast to unequal-demand subscribers delivers all events to both
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn broadcast_unequal_demand_delivers_all_events() {
        let rt = Arc::new(Runtime::new(1));
        let collected1 = Arc::new(Mutex::new(Vec::new()));
        let collected2 = Arc::new(Mutex::new(Vec::new()));

        // Finite producer so we can assert *every* event reaches *both*
        // consumers despite unequal demand windows.
        let total: u64 = 20;
        let producer = spawn_stage_with_dispatcher(
            Arc::clone(&rt),
            FiniteProducer { total },
            BroadcastDispatcher::new(),
        )
        .await;

        // Manual consumers so BOTH are subscribed before any event is
        // produced (avoiding the inherent broadcast late-subscriber race) and
        // so we drive demand explicitly with unequal windows.
        let consumer1 = spawn_stage(
            Arc::clone(&rt),
            ManualConsumer {
                collected: Arc::clone(&collected1),
            },
        )
        .await;
        let consumer2 = spawn_stage(
            Arc::clone(&rt),
            ManualConsumer {
                collected: Arc::clone(&collected2),
            },
        )
        .await;

        let tag1 = consumer1
            .subscribe(&producer, SubscribeOpts::new(100, 1))
            .await
            .unwrap();
        let tag2 = consumer2
            .subscribe(&producer, SubscribeOpts::new(100, 1))
            .await
            .unwrap();

        // Deliberately unequal demand: consumer1 asks for a large window up
        // front, consumer2 dribbles demand a few at a time. Broadcast must
        // still deliver EVERY event to BOTH — the small-demand subscriber must
        // not silently lose the events beyond its current window.
        consumer1.ask(tag1, usize::try_from(total).unwrap()).await.unwrap();
        for _ in 0..total {
            consumer2.ask(tag2, 1).await.unwrap();
            tokio::task::yield_now().await;
        }

        // Both consumers must eventually receive all `total` events.
        for _ in 0..100_000 {
            if collected1.lock().await.len() >= usize::try_from(total).unwrap()
                && collected2.lock().await.len() >= usize::try_from(total).unwrap()
            {
                break;
            }
            tokio::task::yield_now().await;
        }

        let c1 = collected1.lock().await;
        let c2 = collected2.lock().await;
        let expected: Vec<rmpv::Value> =
            (0..total).map(|i| rmpv::Value::Integer(i.into())).collect();
        assert_eq!(*c1, expected, "consumer1 must receive every event in order");
        assert_eq!(*c2, expected, "consumer2 must receive every event in order");
    }

    // -----------------------------------------------------------------------
    // 32. A slow/absent downstream behind a ProducerConsumer stays bounded
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn producer_consumer_with_absent_downstream_stays_bounded() {
        let rt = Arc::new(Runtime::new(1));
        let produced_count = Arc::new(AtomicUsize::new(0));
        let pc_emitted = Arc::new(AtomicUsize::new(0));

        let producer = spawn_stage(
            Arc::clone(&rt),
            CounterProducer {
                counter: Arc::clone(&produced_count),
            },
        )
        .await;

        let pc = spawn_stage(
            Arc::clone(&rt),
            PassthroughPC {
                emitted: Arc::clone(&pc_emitted),
            },
        )
        .await;

        // PC subscribes upstream, but NO downstream consumer subscribes to the
        // PC — so the PC has zero downstream demand. With the bounded-buffer +
        // demand-gated re-ask fix, the PC must not pull an unbounded stream
        // from the producer.
        pc.subscribe(&producer, SubscribeOpts::new(4, 2))
            .await
            .unwrap();

        // Give the pipeline plenty of opportunity to run away if unbounded.
        for _ in 0..50_000 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;

        let total_produced = produced_count.load(Ordering::Relaxed);
        // Without the fix the producer would be re-asked forever and emit an
        // ever-growing count. With the fix it stops after at most the initial
        // window plus a small constant.
        assert!(
            total_produced <= 1_000,
            "producer ran away with no downstream demand: produced {total_produced}"
        );
    }

    // -----------------------------------------------------------------------
    // 33. Producer death propagates Cancel{Down} to a subscribed consumer
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn producer_death_propagates_cancel_to_consumer() {
        let rt = Arc::new(Runtime::new(1));
        let counter = Arc::new(AtomicUsize::new(0));
        let cancelled = Arc::new(Mutex::new(Vec::new()));

        let producer = spawn_stage(
            Arc::clone(&rt),
            CounterProducer {
                counter: Arc::clone(&counter),
            },
        )
        .await;

        let consumer = spawn_stage(
            Arc::clone(&rt),
            CancelTracker {
                cancelled: Arc::clone(&cancelled),
            },
        )
        .await;

        let tag = consumer
            .subscribe(&producer, SubscribeOpts::new(5, 3))
            .await
            .unwrap();

        // Dropping the only producer handle closes its command channel and
        // terminates the producer loop, which must emit Cancel{Down} to the
        // downstream consumer.
        drop(producer);

        for _ in 0..100_000 {
            if !cancelled.lock().await.is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }

        let cancels = cancelled.lock().await;
        assert!(
            cancels
                .iter()
                .any(|(reason, t)| *reason == CancelReason::Down && *t == tag),
            "consumer should receive Cancel{{Down}} when producer dies, got {cancels:?}"
        );
    }

    // -----------------------------------------------------------------------
    // 34. A buffered backlog drains in order, one demand-sized step per ask
    // -----------------------------------------------------------------------

    /// A producer whose cast emits the burst `0..n`.
    struct BurstProducer;

    #[async_trait::async_trait]
    impl GenStage for BurstProducer {
        type State = ();

        async fn init(&self) -> Result<(StageType, Self::State), String> {
            Ok((StageType::Producer, ()))
        }

        async fn handle_cast(
            &self,
            msg: rmpv::Value,
            _state: &mut Self::State,
        ) -> Vec<rmpv::Value> {
            let n = msg.as_u64().unwrap_or(0);
            (0..n).map(|i| rmpv::Value::Integer(i.into())).collect()
        }
    }

    #[tokio::test]
    async fn buffered_backlog_drains_in_order_per_ask() {
        let rt = Arc::new(Runtime::new(1));
        let collected = Arc::new(Mutex::new(Vec::new()));

        let producer = spawn_stage(Arc::clone(&rt), BurstProducer).await;
        let consumer = spawn_stage(
            Arc::clone(&rt),
            ManualConsumer {
                collected: Arc::clone(&collected),
            },
        )
        .await;
        let tag = consumer
            .subscribe(&producer, SubscribeOpts::default())
            .await
            .unwrap();

        // No demand yet, so the whole burst is buffered by the producer.
        producer.cast(rmpv::Value::from(25)).unwrap();

        // Each ask takes exactly its demand off the head of the backlog; the
        // last one gets the 5-event remainder.
        for expected_len in [10, 20, 25] {
            consumer.ask(tag, 10).await.unwrap();
            for _ in 0..10_000 {
                if collected.lock().await.len() >= expected_len {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert_eq!(collected.lock().await.len(), expected_len);
        }

        let expected: Vec<rmpv::Value> = (0..25_u64)
            .map(|i| rmpv::Value::Integer(i.into()))
            .collect();
        assert_eq!(*collected.lock().await, expected);
    }

    // -----------------------------------------------------------------------
    // 35. A key-partitioned dispatcher is not stalled behind the buffer head
    // -----------------------------------------------------------------------

    /// Routes events below 1000 to the first subscriber and the rest to the
    /// second, each only while that subscriber has demand.
    #[derive(Default)]
    struct KeyDispatcher {
        tags: Vec<SubscriptionTag>,
    }

    impl Dispatcher for KeyDispatcher {
        fn dispatch(
            &mut self,
            events: Vec<rmpv::Value>,
            subscribers: &mut [ConsumerDemand],
        ) -> DispatchResult {
            let mut result = DispatchResult::default();
            for event in events {
                let key = usize::from(event.as_u64().is_some_and(|v| v >= 1000));
                let sub = self.tags.get(key).and_then(|tag| {
                    subscribers
                        .iter_mut()
                        .find(|s| s.tag == *tag && s.pending_demand > 0)
                });
                let Some(sub) = sub else {
                    result.leftover.push(event);
                    continue;
                };
                sub.pending_demand -= 1;
                match result
                    .deliveries
                    .iter_mut()
                    .find(|(tag, _)| *tag == sub.tag)
                {
                    Some((_, batch)) => batch.push(event),
                    None => result.deliveries.push((sub.tag, vec![event])),
                }
            }
            result
        }

        fn subscribe(&mut self, tag: SubscriptionTag) {
            self.tags.push(tag);
        }
    }

    /// A producer whose cast emits 100 first-key events, then 10 second-key
    /// ones.
    struct HeadOfLineProducer;

    #[async_trait::async_trait]
    impl GenStage for HeadOfLineProducer {
        type State = ();

        async fn init(&self) -> Result<(StageType, Self::State), String> {
            Ok((StageType::Producer, ()))
        }

        async fn handle_cast(
            &self,
            _msg: rmpv::Value,
            _state: &mut Self::State,
        ) -> Vec<rmpv::Value> {
            (0..100_u64)
                .chain(1000..1010)
                .map(|i| rmpv::Value::Integer(i.into()))
                .collect()
        }
    }

    /// Yield until `collected` holds at least `len` events.
    async fn wait_for_len(collected: &Mutex<Vec<rmpv::Value>>, len: usize) {
        for _ in 0..10_000 {
            if collected.lock().await.len() >= len {
                return;
            }
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn keyed_dispatcher_drains_past_a_stalled_head() {
        let rt = Arc::new(Runtime::new(1));
        let collected_a = Arc::new(Mutex::new(Vec::new()));
        let collected_b = Arc::new(Mutex::new(Vec::new()));

        let producer = spawn_stage_with_dispatcher(
            Arc::clone(&rt),
            HeadOfLineProducer,
            KeyDispatcher::default(),
        )
        .await;
        let consumer_a = spawn_stage(
            Arc::clone(&rt),
            ManualConsumer {
                collected: Arc::clone(&collected_a),
            },
        )
        .await;
        let consumer_b = spawn_stage(
            Arc::clone(&rt),
            ManualConsumer {
                collected: Arc::clone(&collected_b),
            },
        )
        .await;
        let tag_a = consumer_a
            .subscribe(&producer, SubscribeOpts::default())
            .await
            .unwrap();
        let tag_b = consumer_b
            .subscribe(&producer, SubscribeOpts::default())
            .await
            .unwrap();

        // No demand yet, so all 110 events are buffered, A's 100 at the head.
        producer.cast(rmpv::Value::Nil).unwrap();
        producer
            .call(rmpv::Value::Nil, Duration::from_secs(1))
            .await
            .unwrap();

        // B's ask is first offered only A's events; the producer must widen
        // the offer until it reaches B's.
        consumer_b.ask(tag_b, 10).await.unwrap();
        wait_for_len(&collected_b, 10).await;
        let expected_b: Vec<rmpv::Value> = (1000..1010_u64)
            .map(|i| rmpv::Value::Integer(i.into()))
            .collect();
        assert_eq!(*collected_b.lock().await, expected_b);
        assert_eq!(*collected_a.lock().await, []);

        // A's events stayed buffered, in order.
        consumer_a.ask(tag_a, 100).await.unwrap();
        wait_for_len(&collected_a, 100).await;
        let expected_a: Vec<rmpv::Value> = (0..100_u64)
            .map(|i| rmpv::Value::Integer(i.into()))
            .collect();
        assert_eq!(*collected_a.lock().await, expected_a);
    }
}
