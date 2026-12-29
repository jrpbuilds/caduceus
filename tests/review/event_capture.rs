use caduceus::infra::logging::build_test_subscriber;

pub struct Capture {
    _guard: tracing::subscriber::DefaultGuard,
    _uncaptured: tracing::Dispatch,
    log: tempfile::NamedTempFile,
}

impl Capture {
    pub fn start() -> Self {
        let log = tempfile::NamedTempFile::new().expect("event log");
        let writer = std::sync::Mutex::new(log.reopen().expect("event writer"));
        // A parallel poll can register the callsite first on a thread with no subscriber.
        // Two live dispatches make tracing consult both interests instead of caching that
        // thread's lack of interest for every poll.
        let uncaptured = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let guard = tracing::subscriber::set_default(build_test_subscriber(writer));
        tracing::callsite::rebuild_interest_cache();
        Self {
            _guard: guard,
            _uncaptured: uncaptured,
            log,
        }
    }

    pub fn events(&self, prefix: &str) -> Vec<serde_json::Value> {
        std::fs::read_to_string(self.log.path())
            .expect("read events")
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("JSON log"))
            .filter(|line| {
                line["fields"]["event"]
                    .as_str()
                    .is_some_and(|name| name.starts_with(prefix))
            })
            .collect()
    }
}
