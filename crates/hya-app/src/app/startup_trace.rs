//! Opt-in startup phase marks (`HYA_STARTUP_TRACE=1|true`, or `HYA_STARTUP_TRACE_FILE`).

#[must_use]
pub(crate) fn enabled() -> bool {
    std::env::var_os("HYA_STARTUP_TRACE").is_some_and(|v| {
        matches!(
            v.to_string_lossy().to_ascii_lowercase().as_str(),
            "1" | "true"
        )
    })
}

pub fn mark(mark: &str, detail: Option<&str>) {
    let file = std::env::var_os("HYA_STARTUP_TRACE_FILE");
    if !enabled() && file.is_none() {
        return;
    }
    let wall_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let mut val = serde_json::json!({ "hya_startup": true, "mark": mark, "wall_ms": wall_ms, "pid": std::process::id() });
    if let Some(d) = detail {
        val["detail"] = serde_json::Value::String(d.to_owned());
    }
    let line = val.to_string();
    if enabled() {
        eprintln!("{line}");
    }
    if let Some(path) = file
        && let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    {
        use std::io::Write as _;
        let _ = f.write_all(format!("{line}\n").as_bytes());
    }
}
