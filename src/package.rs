//! Read-only snapshot of Relay's own source files, embedded with each build.
use serde_json::{json, Value};
use std::collections::BTreeMap;

macro_rules! source_files {
    ($($path:literal),+ $(,)?) => {
        &[$(($path, include_bytes!(concat!("../", $path)) as &[u8])),+]
    };
}

const FILES: &[(&str, &[u8])] = source_files![
    "Cargo.toml",
    "Cargo.lock",
    "README.md",
    "build.rs",
    "build-macos.sh",
    "src/main.rs",
    "src/agents.rs",
    "src/projects.rs",
    "src/review.rs",
    "src/package.rs",
    "ui/index.html",
    "ui/macos.css",
    "native/Info.plist",
    "native/window.m",
    "native/Relay.icns",
    "integrations/weekly_limits.py",
];

pub fn preview(path: &str) -> Result<Value, String> {
    if let Some((_, bytes)) = FILES.iter().find(|(name, _)| *name == path) {
        let text = std::str::from_utf8(bytes)
            .map_err(|_| "바이너리 리소스입니다. 텍스트 파일을 선택하세요.".to_string())?;
        return Ok(json!({"path": path, "text": text, "truncated": false}));
    }
    let prefix = if path.is_empty() {
        String::new()
    } else {
        format!("{path}/")
    };
    let mut entries = BTreeMap::new();
    for (name, _) in FILES {
        if let Some(rest) = name.strip_prefix(&prefix) {
            let (leaf, dir) = rest
                .split_once('/')
                .map_or((rest, false), |(s, _)| (s, true));
            entries.insert(
                (!dir, leaf),
                json!({"name":leaf,"path":format!("{prefix}{leaf}"),"dir":dir}),
            );
        }
    }
    if entries.is_empty() {
        return Err("Relay 패키지에서 경로를 찾을 수 없습니다.".into());
    }
    Ok(json!({"path":path, "entries":entries.into_values().collect::<Vec<_>>()}))
}
