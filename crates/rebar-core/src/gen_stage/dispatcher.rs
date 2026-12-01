use super::types::SubscriptionTag;

/// Tracks a single downstream consumer's demand within a dispatcher.
#[derive(Debug)]
pub struct ConsumerDemand {
    /// The subscription tag identifying this consumer.
    pub tag: SubscriptionTag,
    /// How many events this consumer is still willing to receive.
    pub pending_demand: usize,
}

impl ConsumerDemand {
    /// Create a new `ConsumerDemand` with the given tag and zero demand.
    #[must_use]
    pub const fn new(tag: SubscriptionTag) -> Self {
        Self {
            tag,
            pending_demand: 0,
        }
    }
}

/// Strategy for distributing events to downstream consumers.
///
/// Implementors decide how batches of events are split across multiple
/// consumers, taking their individual pending demand into account.
pub trait Dispatcher: Send + Sync + 'static {
    /// Dispatch `events` to the given `subscribers`.
    ///
    /// Returns any events that could not be dispatched (e.g. because no
    /// subscriber has remaining demand). These will be buffered by the engine,
    /// which offers them again from the head of its buffer when demand
    /// arrives; see [`places_prefix`](Self::places_prefix).
    fn dispatch(
        &mut self,
        events: Vec<rmpv::Value>,
        subscribers: &mut [ConsumerDemand],
    ) -> DispatchResult;

    /// Notify the dispatcher that a subscriber has been added.
    fn subscribe(&mut self, _tag: SubscriptionTag) {}

    /// Notify the dispatcher that a subscriber has been removed.
    fn cancel(&mut self, _tag: SubscriptionTag) {}

    /// Whether this dispatcher only ever places a prefix of the events it is
    /// offered: once it leaves an event undispatched, it leaves every later
    /// one too. Both built-in dispatchers do.
    ///
    /// When draining its buffer, the engine first offers events up to the
    /// subscribers' total pending demand. If demand remains, a dispatcher that
    /// may place events out of order (for example by key, leaving the head
    /// for a subscriber without demand) is offered progressively more of the
    /// buffer, up to all of it. Returning `true` skips that search, which
    /// cannot place anything more for a prefix dispatcher.
    fn places_prefix(&self) -> bool {
        false
    }
}

/// The result of a dispatch operation.
///
/// Contains per-subscriber batches and any leftover events that could not
/// be delivered because no subscriber had remaining demand.
#[derive(Debug, Default)]
pub struct DispatchResult {
    /// Events to send to each subscriber, keyed by `SubscriptionTag`.
    pub deliveries: Vec<(SubscriptionTag, Vec<rmpv::Value>)>,
    /// Events that could not be dispatched and should be buffered.
    pub leftover: Vec<rmpv::Value>,
}

// ---------------------------------------------------------------------------
// DemandDispatcher
// ---------------------------------------------------------------------------

/// Distributes events to consumers sequentially based on their pending demand.
///
/// Each consumer receives events up to its pending demand, in subscription
/// order. Any events remaining after all consumers are satisfied are returned
/// as leftover for buffering.
pub struct DemandDispatcher;

impl DemandDispatcher {
    /// Create a new `DemandDispatcher`.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Default for DemandDispatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl Dispatcher for DemandDispatcher {
    fn dispatch(
        &mut self,
        events: Vec<rmpv::Value>,
        subscribers: &mut [ConsumerDemand],
    ) -> DispatchResult {
        let mut remaining = events;
        let mut deliveries = Vec::new();

        for sub in subscribers.iter_mut() {
            if remaining.is_empty() {
                break;
            }
            if sub.pending_demand == 0 {
                continue;
            }

            let take = remaining.len().min(sub.pending_demand);
            let batch = split_front(&mut remaining, take);
            sub.pending_demand -= take;
            deliveries.push((sub.tag, batch));
        }

        DispatchResult {
            deliveries,
            leftover: remaining,
        }
    }

    fn places_prefix(&self) -> bool {
        true
    }
}

/// Split the first `n` events off `events`, leaving the rest in place. Taking
/// every event moves the buffer itself instead of copying it into a new one.
fn split_front(events: &mut Vec<rmpv::Value>, n: usize) -> Vec<rmpv::Value> {
    if n >= events.len() {
        std::mem::take(events)
    } else {
        events.drain(..n).collect()
    }
}

// ---------------------------------------------------------------------------
// BroadcastDispatcher
// ---------------------------------------------------------------------------

/// Sends every event to every subscribed consumer, ignoring individual demand.
///
/// Every subscriber receives the same event batch. Pending demand is
/// decremented by the number of events delivered.
pub struct BroadcastDispatcher;

impl BroadcastDispatcher {
    /// Create a new `BroadcastDispatcher`.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Default for BroadcastDispatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl Dispatcher for BroadcastDispatcher {
    fn dispatch(
        &mut self,
        events: Vec<rmpv::Value>,
        subscribers: &mut [ConsumerDemand],
    ) -> DispatchResult {
        if events.is_empty() || subscribers.is_empty() {
            return DispatchResult {
                deliveries: Vec::new(),
                leftover: events,
            };
        }

        // Broadcast semantics: every subscriber must eventually receive every
        // event in order. We can therefore only dispatch as many events as the
        // *least*-demanding subscriber can currently accept; the remainder is
        // returned as leftover so it is re-delivered to ALL subscribers once
        // demand recovers. Dispatching `min(its_demand)` to each subscriber
        // independently (the old behaviour) permanently drops events for the
        // lower-demand subscribers.
        let min_demand = subscribers
            .iter()
            .map(|s| s.pending_demand)
            .min()
            .unwrap_or(0);

        if min_demand == 0 {
            // At least one subscriber has no demand: buffer everything so no
            // subscriber is skipped.
            return DispatchResult {
                deliveries: Vec::new(),
                leftover: events,
            };
        }

        let take = events.len().min(min_demand);
        let mut remaining = events;
        let batch = split_front(&mut remaining, take);

        let mut deliveries = Vec::with_capacity(subscribers.len());
        if let Some((last, rest)) = subscribers.split_last_mut() {
            for sub in rest {
                sub.pending_demand = sub.pending_demand.saturating_sub(take);
                deliveries.push((sub.tag, batch.clone()));
            }
            // The last subscriber takes the batch itself rather than a copy.
            last.pending_demand = last.pending_demand.saturating_sub(take);
            deliveries.push((last.tag, batch));
        }

        DispatchResult {
            deliveries,
            leftover: remaining,
        }
    }

    fn places_prefix(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_events(n: usize) -> Vec<rmpv::Value> {
        (0..n)
            .map(|i| rmpv::Value::Integer(rmpv::Integer::from(i as u64)))
            .collect()
    }

    // -----------------------------------------------------------------------
    // DemandDispatcher tests
    // -----------------------------------------------------------------------

    #[test]
    fn demand_dispatcher_single_consumer() {
        let mut dispatcher = DemandDispatcher::new();
        let tag = SubscriptionTag::next();
        let mut subs = vec![ConsumerDemand {
            tag,
            pending_demand: 5,
        }];

        let result = dispatcher.dispatch(make_events(3), &mut subs);
        assert_eq!(result.deliveries.len(), 1);
        assert_eq!(result.deliveries[0].0, tag);
        assert_eq!(result.deliveries[0].1.len(), 3);
        assert_eq!(result.leftover, []);
        assert_eq!(subs[0].pending_demand, 2);
    }

    #[test]
    fn demand_dispatcher_distributes_by_demand() {
        let mut dispatcher = DemandDispatcher::new();
        let tag1 = SubscriptionTag::next();
        let tag2 = SubscriptionTag::next();
        let mut subs = vec![
            ConsumerDemand {
                tag: tag1,
                pending_demand: 3,
            },
            ConsumerDemand {
                tag: tag2,
                pending_demand: 3,
            },
        ];

        let result = dispatcher.dispatch(make_events(5), &mut subs);
        // First consumer gets 3 (its full demand), second gets 2
        assert_eq!(result.deliveries.len(), 2);
        assert_eq!(result.deliveries[0].1.len(), 3);
        assert_eq!(result.deliveries[1].1.len(), 2);
        assert_eq!(result.leftover, []);
    }

    #[test]
    fn demand_dispatcher_respects_zero_demand() {
        let mut dispatcher = DemandDispatcher::new();
        let tag = SubscriptionTag::next();
        let mut subs = vec![ConsumerDemand {
            tag,
            pending_demand: 0,
        }];

        let result = dispatcher.dispatch(make_events(5), &mut subs);
        assert_eq!(result.deliveries, []);
        assert_eq!(result.leftover.len(), 5);
    }

    #[test]
    fn demand_dispatcher_buffers_excess() {
        let mut dispatcher = DemandDispatcher::new();
        let tag = SubscriptionTag::next();
        let mut subs = vec![ConsumerDemand {
            tag,
            pending_demand: 2,
        }];

        let result = dispatcher.dispatch(make_events(5), &mut subs);
        assert_eq!(result.deliveries[0].1.len(), 2);
        assert_eq!(result.leftover.len(), 3);
    }

    #[test]
    fn demand_dispatcher_no_subscribers() {
        let mut dispatcher = DemandDispatcher::new();
        let mut subs: Vec<ConsumerDemand> = vec![];
        let result = dispatcher.dispatch(make_events(5), &mut subs);
        assert_eq!(result.deliveries, []);
        assert_eq!(result.leftover.len(), 5);
    }

    #[test]
    fn demand_dispatcher_empty_events() {
        let mut dispatcher = DemandDispatcher::new();
        let tag = SubscriptionTag::next();
        let mut subs = vec![ConsumerDemand {
            tag,
            pending_demand: 5,
        }];

        let result = dispatcher.dispatch(vec![], &mut subs);
        assert_eq!(result.deliveries, []);
        assert_eq!(result.leftover, []);
    }

    // -----------------------------------------------------------------------
    // BroadcastDispatcher tests
    // -----------------------------------------------------------------------

    #[test]
    fn broadcast_dispatcher_all_receive() {
        let mut dispatcher = BroadcastDispatcher::new();
        let tag1 = SubscriptionTag::next();
        let tag2 = SubscriptionTag::next();
        let mut subs = vec![
            ConsumerDemand {
                tag: tag1,
                pending_demand: 10,
            },
            ConsumerDemand {
                tag: tag2,
                pending_demand: 10,
            },
        ];

        let result = dispatcher.dispatch(make_events(3), &mut subs);
        assert_eq!(result.deliveries.len(), 2);
        assert_eq!(result.deliveries[0].1.len(), 3);
        assert_eq!(result.deliveries[1].1.len(), 3);
        assert_eq!(result.leftover, []);
    }

    #[test]
    fn broadcast_dispatcher_no_demand_buffers() {
        let mut dispatcher = BroadcastDispatcher::new();
        let tag = SubscriptionTag::next();
        let mut subs = vec![ConsumerDemand {
            tag,
            pending_demand: 0,
        }];

        let result = dispatcher.dispatch(make_events(3), &mut subs);
        assert_eq!(result.deliveries, []);
        assert_eq!(result.leftover.len(), 3);
    }

    #[test]
    fn broadcast_dispatcher_empty_events() {
        let mut dispatcher = BroadcastDispatcher::new();
        let tag = SubscriptionTag::next();
        let mut subs = vec![ConsumerDemand {
            tag,
            pending_demand: 5,
        }];

        let result = dispatcher.dispatch(vec![], &mut subs);
        assert_eq!(result.deliveries, []);
        assert_eq!(result.leftover, []);
    }

    #[test]
    fn broadcast_dispatcher_limits_by_demand() {
        let mut dispatcher = BroadcastDispatcher::new();
        let tag = SubscriptionTag::next();
        let mut subs = vec![ConsumerDemand {
            tag,
            pending_demand: 2,
        }];

        let result = dispatcher.dispatch(make_events(5), &mut subs);
        assert_eq!(result.deliveries.len(), 1);
        // Gets min(5, 2) = 2 events
        assert_eq!(result.deliveries[0].1.len(), 2);
    }

    #[test]
    fn broadcast_dispatcher_unequal_demand_buffers_remainder() {
        // Regression for the silent fan-out data loss: with subscribers at
        // demand 5 and 2, a 5-event batch must dispatch only min(5,2)=2 events
        // to BOTH subscribers and buffer the remaining 3 for redelivery —
        // rather than giving the lower-demand subscriber only events it can
        // hold and permanently dropping the rest.
        let mut dispatcher = BroadcastDispatcher::new();
        let tag1 = SubscriptionTag::next();
        let tag2 = SubscriptionTag::next();
        let mut subs = vec![
            ConsumerDemand {
                tag: tag1,
                pending_demand: 5,
            },
            ConsumerDemand {
                tag: tag2,
                pending_demand: 2,
            },
        ];

        let result = dispatcher.dispatch(make_events(5), &mut subs);
        assert_eq!(result.deliveries.len(), 2);
        // Both subscribers receive the same first 2 events.
        assert_eq!(result.deliveries[0].1.len(), 2);
        assert_eq!(result.deliveries[1].1.len(), 2);
        assert_eq!(result.deliveries[0].1, result.deliveries[1].1);
        // The remaining 3 events are buffered, not dropped.
        assert_eq!(result.leftover.len(), 3);
        assert_eq!(subs[0].pending_demand, 3);
        assert_eq!(subs[1].pending_demand, 0);

        // When the slow subscriber regains demand, the buffered events are
        // delivered to everyone — so both eventually see all 5 events.
        subs[1].pending_demand = 3;
        let result2 = dispatcher.dispatch(result.leftover, &mut subs);
        assert_eq!(result2.deliveries[0].1.len(), 3);
        assert_eq!(result2.deliveries[1].1.len(), 3);
        assert_eq!(result2.leftover, []);
    }
}
