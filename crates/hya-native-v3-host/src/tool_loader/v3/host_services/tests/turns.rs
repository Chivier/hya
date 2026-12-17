use super::*;
use abi::{
    HostRuntime as _, TurnAdmission, TurnOutcome, TurnSpawnRequest, TurnStartRequest, TurnStarted,
    TurnStatus, ports::Call,
};

#[derive(Default)]
struct Turns(AtomicUsize);

impl ports::TurnControl for Turns {
    fn run_bundle_turn<'a>(
        &'a self,
        bundle: &'a str,
        request: TurnStartRequest,
        admission: Option<Arc<dyn TurnAdmission>>,
        started: Option<TurnStarted>,
        cancel: CancellationToken,
    ) -> Call<'a, TurnOutcome> {
        self.0.fetch_add(1, Ordering::SeqCst);
        assert_eq!(bundle, "test/caller");
        assert_eq!(request.start, abi::TurnStart::IfIdle);
        assert!(started.is_some() && admission.is_some() && cancel.is_cancelled());
        Box::pin(async { Err(abi::HostError::Cancelled) })
    }
    fn run_turn<'a>(&'a self, _: TurnStartRequest, _: CancellationToken) -> Call<'a, TurnOutcome> {
        unreachable!()
    }
    fn stop_fenced_sidecar<'a>(&'a self, _: ActorClaim) -> Call<'a, ()> {
        unreachable!()
    }
    fn spawn_session_and_run<'a>(
        &'a self,
        _: TurnSpawnRequest,
        _: CancellationToken,
    ) -> Call<'a, TurnOutcome> {
        unreachable!()
    }
    fn cancel_turn<'a>(
        &'a self,
        _: SessionId,
        _: Option<String>,
        _: Option<String>,
    ) -> Call<'a, bool> {
        unreachable!()
    }
    fn turn_status<'a>(&'a self, _: SessionId) -> Call<'a, TurnStatus> {
        unreachable!()
    }
    fn user_text<'a>(&'a self, _: SessionId, _: String) -> Call<'a, String> {
        unreachable!()
    }
    fn spawn_bundle_session_and_run<'a>(
        &'a self,
        _: &'a str,
        _: TurnSpawnRequest,
        _: Option<TurnStarted>,
        _: CancellationToken,
    ) -> Call<'a, TurnOutcome> {
        unreachable!()
    }
    fn run_turn_with_admission<'a>(
        &'a self,
        _: TurnStartRequest,
        _: Arc<dyn TurnAdmission>,
        _: CancellationToken,
    ) -> Call<'a, TurnOutcome> {
        unreachable!()
    }
}

struct NoAdmission;
impl TurnAdmission for NoAdmission {
    fn admit(&self, _: Option<TurnId>, _: CancellationToken) -> Call<'_, Option<MessageId>> {
        unreachable!()
    }
}

#[tokio::test]
async fn cancellation_and_callbacks_cross_the_facade_exactly_once() {
    let turns = Arc::new(Turns::default());
    let host = ports::HostPorts {
        turns: turns.clone(),
        ..ports::HostPorts::from_runtime(Arc::new(abi::NoHost))
    };
    let request = TurnStartRequest {
        session: SessionId::new(),
        prompt: None,
        agent: None,
        model: None,
        system_override: None,
        metadata: None,
        actor_claim: None,
        guidance: None,
        route: None,
        start: abi::TurnStart::IfIdle,
    };
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let notify = || -> Option<TurnStarted> {
        Some(Box::new(|_, _| panic!("cancelled call emitted started")))
    };
    let direct = host
        .turns
        .run_bundle_turn(
            "test/caller",
            request.clone(),
            Some(Arc::new(NoAdmission)),
            notify(),
            cancellation.clone(),
        )
        .await;
    assert_eq!(turns.0.load(Ordering::SeqCst), 1);
    let forwarded = host
        .run_bundle_turn(
            "test/caller",
            request,
            Some(Arc::new(NoAdmission)),
            notify(),
            cancellation,
        )
        .await;
    assert_eq!(turns.0.load(Ordering::SeqCst), 2);
    assert_eq!(direct, forwarded);
    assert_eq!(direct, Err(abi::HostError::Cancelled));
}
