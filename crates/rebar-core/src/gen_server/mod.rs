pub mod engine;
pub mod types;

pub use engine::*;
pub use types::*;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::ProcessId;
    use crate::runtime::Runtime;
    use std::sync::Arc;
    use std::time::Duration;

    // Test: GenServer trait is object-safe enough to implement
    struct CounterServer;

    #[async_trait::async_trait]
    impl GenServer for CounterServer {
        type State = u64;
        type Call = String;
        type Cast = String;
        type Reply = u64;

        async fn init(&self, _ctx: &GenServerContext) -> Result<Self::State, String> {
            Ok(0)
        }

        async fn handle_call(
            &self,
            msg: Self::Call,
            _from: ProcessId,
            state: &mut Self::State,
            _ctx: &GenServerContext,
        ) -> Self::Reply {
            if msg == "get" {
                *state
            } else {
                0
            }
        }

        async fn handle_cast(
            &self,
            msg: Self::Cast,
            state: &mut Self::State,
            _ctx: &GenServerContext,
        ) {
            if msg == "inc" {
                *state += 1;
            }
        }
    }

    #[test]
    fn gen_server_context_has_pid() {
        let ctx = GenServerContext::new(ProcessId::new(1, 5));
        assert_eq!(ctx.self_pid(), ProcessId::new(1, 5));
    }

    #[test]
    fn call_error_display() {
        let err = CallError::Timeout;
        assert!(format!("{err}").contains("timeout"));
        let err = CallError::ServerDead;
        assert!(format!("{err}").contains("dead"));
    }

    #[tokio::test]
    async fn spawn_gen_server_returns_ref_with_pid() {
        let rt = Arc::new(Runtime::new(1));
        let server_ref = spawn_gen_server(Arc::clone(&rt), CounterServer).await;
        assert_eq!(server_ref.pid().node_id(), 1);
    }

    #[tokio::test]
    async fn gen_server_call_returns_reply() {
        let rt = Arc::new(Runtime::new(1));
        let server_ref = spawn_gen_server(Arc::clone(&rt), CounterServer).await;
        let reply = server_ref
            .call("get".to_string(), Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(reply, 0);
    }

    #[tokio::test]
    async fn gen_server_cast_then_call() {
        let rt = Arc::new(Runtime::new(1));
        let server_ref = spawn_gen_server(Arc::clone(&rt), CounterServer).await;
        server_ref.cast("inc".to_string()).unwrap();
        // Not needed for ordering (calls and casts share one FIFO queue); kept
        // so the cast is also processed before the call is even sent.
        tokio::task::yield_now().await;
        let reply = server_ref
            .call("get".to_string(), Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(reply, 1);
    }

    #[tokio::test]
    async fn gen_server_multiple_casts() {
        let rt = Arc::new(Runtime::new(1));
        let server_ref = spawn_gen_server(Arc::clone(&rt), CounterServer).await;
        for _ in 0..10 {
            server_ref.cast("inc".to_string()).unwrap();
        }
        // Not needed for ordering (calls and casts share one FIFO queue); kept
        // so the casts are also processed before the call is even sent.
        tokio::task::yield_now().await;
        let reply = server_ref
            .call("get".to_string(), Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(reply, 10);
    }

    #[tokio::test]
    async fn gen_server_call_never_overtakes_earlier_casts() {
        let rt = Arc::new(Runtime::new(1));
        let server_ref = spawn_gen_server(Arc::clone(&rt), CounterServer).await;
        for _ in 0..10 {
            server_ref.cast("inc".to_string()).unwrap();
        }
        // No yield: the server has not run yet, so all ten casts are still
        // queued when the call arrives and must be handled before it.
        let reply = server_ref
            .call("get".to_string(), Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(reply, 10);
    }

    #[tokio::test]
    async fn gen_server_sys_command_jumps_queued_casts() {
        let rt = Arc::new(Runtime::new(1));
        let server_ref = spawn_gen_server(Arc::clone(&rt), CounterServer).await;
        for _ in 0..10 {
            server_ref.cast("inc".to_string()).unwrap();
        }
        // Sys commands keep priority over a backlog: the state is read before
        // any of the casts queued ahead of the command runs.
        let state = server_ref
            .sys_get_state(Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(state, 0);
        let reply = server_ref
            .call("get".to_string(), Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(reply, 10);
    }

    #[tokio::test]
    async fn gen_server_call_timeout() {
        struct SlowServer;

        #[async_trait::async_trait]
        impl GenServer for SlowServer {
            type State = ();
            type Call = ();
            type Cast = ();
            type Reply = ();

            async fn init(&self, _ctx: &GenServerContext) -> Result<Self::State, String> {
                Ok(())
            }

            async fn handle_call(
                &self,
                _msg: Self::Call,
                _from: ProcessId,
                _state: &mut Self::State,
                _ctx: &GenServerContext,
            ) -> Self::Reply {
                tokio::time::sleep(Duration::from_secs(10)).await;
            }

            async fn handle_cast(
                &self,
                _msg: Self::Cast,
                _state: &mut Self::State,
                _ctx: &GenServerContext,
            ) {
            }
        }

        let rt = Arc::new(Runtime::new(1));
        let server_ref = spawn_gen_server(Arc::clone(&rt), SlowServer).await;
        let result = server_ref.call((), Duration::from_millis(50)).await;
        assert!(matches!(result, Err(CallError::Timeout)));
    }

    #[tokio::test]
    async fn gen_server_skips_calls_abandoned_while_queued() {
        enum TallyCall {
            Inc,
            Get,
            Stall(Duration),
        }

        struct Tally;

        #[async_trait::async_trait]
        impl GenServer for Tally {
            type State = u64;
            type Call = TallyCall;
            type Cast = ();
            type Reply = u64;

            async fn init(&self, _ctx: &GenServerContext) -> Result<Self::State, String> {
                Ok(0)
            }

            async fn handle_call(
                &self,
                msg: Self::Call,
                _from: ProcessId,
                state: &mut Self::State,
                _ctx: &GenServerContext,
            ) -> Self::Reply {
                match msg {
                    TallyCall::Inc => *state += 1,
                    TallyCall::Get => {}
                    TallyCall::Stall(pause) => tokio::time::sleep(pause).await,
                }
                *state
            }

            async fn handle_cast(
                &self,
                _msg: Self::Cast,
                _state: &mut Self::State,
                _ctx: &GenServerContext,
            ) {
            }
        }

        let rt = Arc::new(Runtime::new(1));
        let server_ref = spawn_gen_server(Arc::clone(&rt), Tally).await;
        let tiny = Duration::from_millis(20);
        let ample = Duration::from_secs(5);

        // Suspended: the increment times out while parked; after resume the
        // server skips it instead of applying it.
        server_ref.sys_suspend(ample).await.unwrap();
        let abandoned = server_ref.call(TallyCall::Inc, tiny).await;
        assert!(matches!(abandoned, Err(CallError::Timeout)));
        server_ref.sys_resume(ample).await.unwrap();
        assert_eq!(server_ref.call(TallyCall::Get, ample).await.unwrap(), 0);

        // Busy: the increment times out queued behind a slow call, and is
        // skipped once the server gets to it.
        let busy = {
            let server_ref = server_ref.clone();
            tokio::spawn(async move {
                server_ref
                    .call(TallyCall::Stall(Duration::from_millis(300)), ample)
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(10)).await;
        let abandoned = server_ref.call(TallyCall::Inc, tiny).await;
        assert!(matches!(abandoned, Err(CallError::Timeout)));
        assert_eq!(busy.await.unwrap().unwrap(), 0);

        // Calls whose callers are still waiting run as usual.
        assert_eq!(server_ref.call(TallyCall::Inc, ample).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn gen_server_ref_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<GenServerRef<CounterServer>>();
    }
}
