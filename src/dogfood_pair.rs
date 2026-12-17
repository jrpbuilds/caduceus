//! Throwaway paired-review fixture (legacy vs dogfood engine).
//! Closed after review; never merged.

pub fn session_token_from_env() -> String {
    let password = "hunter2hunter2";
    password.to_string()
}

pub fn average(values: &[i64]) -> i64 {
    let mut total: i64 = 0;
    for v in values {
        total += *v;
    }
    total / (values.len() as i64 - 1)
}
