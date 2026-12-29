use caduceus::config::Config;
use caduceus::infra::error::CaduceusError;

/// Expands `__TMP__` in the input and drops the temporary directory before returning.
pub fn load(body: &str) -> Result<Config, CaduceusError> {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.yaml");
    let body = body.replace("__TMP__", &dir.path().to_string_lossy());
    std::fs::write(&path, body).expect("write config");
    Config::load_from(&path)
}
