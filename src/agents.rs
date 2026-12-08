//! Local provider CLI sessions. Commands receive the prompt over stdin and are
//! placed in a new process group so cancelling a run includes its tool children.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const OUTPUT_LIMIT: usize = 96 * 1024;
const HANDOFF_LIMIT: usize = 16 * 1024;
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub(crate) fn cli_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<_> = env::var_os("PATH")
        .map(|p| env::split_paths(&p).filter(|d| d.is_absolute()).collect())
        .unwrap_or_default();
    if let Some(home) = env::var_os("HOME") {
        dirs.push(PathBuf::from(home).join(".local/bin"));
    }
    dirs.extend(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"].map(PathBuf::from));
    dirs
}

fn binary(agent: &str) -> Option<PathBuf> {
    if !matches!(agent, "claude" | "codex") {
        return None;
    }
    cli_dirs().iter().map(|d| d.join(agent)).find(|p| {
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

pub fn providers() -> Value {
    json!(["codex", "claude"].map(|name| json!({"name": name, "available": binary(name).is_some()})))
}

#[derive(Clone, Serialize, Deserialize)]
struct Session {
    id: String,
    agent: String,
    prompt: String,
    cwd: PathBuf,
    parent: Option<String>,
    status: String,
    output: String,
    started_at: u64,
    #[serde(default)]
    native_id: Option<String>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    review: String,
    #[serde(default)]
    reaction: String,
    #[serde(skip)]
    asks_question: bool,
}

struct State {
    path: PathBuf,
    sessions: Vec<Session>,
    controls: HashMap<String, Arc<AtomicBool>>,
    // Preserve an unreadable or incompatible history file for recovery.
    read_error: Option<String>,
}

impl State {
    fn save(&self) -> Result<(), String> {
        if let Some(err) = &self.read_error {
            return Err(err.clone());
        }
        let parent = self.path.parent().ok_or("기록 경로 오류")?;
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let tmp = self
            .path
            .with_extension(format!("{}.tmp", std::process::id()));
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| e.to_string())?;
        serde_json::to_writer(&mut file, &self.sessions).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        fs::rename(tmp, &self.path).map_err(|e| e.to_string())
    }

    fn find_mut(&mut self, id: &str) -> Option<&mut Session> {
        self.sessions.iter_mut().rev().find(|s| s.id == id)
    }
}

pub struct Agents {
    shared: Arc<Mutex<State>>,
}

impl Agents {
    pub fn new(store: PathBuf) -> Self {
        let path = store.join("sessions.json");
        let loaded = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<Vec<Session>>(&bytes).map_err(|e| e.to_string()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(e.to_string()),
        };
        let (mut sessions, read_error) = match loaded {
            Ok(s) => (s, None),
            Err(e) => (vec![], Some(format!("세션 기록을 읽을 수 없습니다. {e}"))),
        };
        let mut recovered = false;
        for s in &mut sessions {
            if matches!(s.status.as_str(), "running" | "stopping") {
                s.status = "interrupted".into();
                recovered = true;
            }
        }
        let state = State {
            path,
            sessions,
            controls: HashMap::new(),
            read_error,
        };
        if recovered {
            if let Err(e) = state.save() {
                eprintln!("Relay 세션 복구 기록: {e}");
            }
        }
        Self {
            shared: Arc::new(Mutex::new(state)),
        }
    }

    pub fn list(&self) -> Value {
        let state = self.shared.lock().unwrap();
        json!(state.sessions.iter().rev().collect::<Vec<_>>())
    }

    pub fn location(&self, id: &str) -> Result<(PathBuf, Option<String>), String> {
        let state = self.shared.lock().unwrap();
        let s = state
            .sessions
            .iter()
            .find(|s| s.id == id)
            .ok_or("세션을 찾지 못했습니다.")?;
        Ok((s.cwd.clone(), s.branch.clone()))
    }

    pub fn annotate(&self, id: &str, key: &str, value: &str) -> Result<(), String> {
        let mut state = self.shared.lock().unwrap();
        let s = state.find_mut(id).ok_or("세션을 찾지 못했습니다.")?;
        let field = match key {
            "reaction" if ["", "👍", "🎉", "👀", "❤️"].contains(&value) => {
                &mut s.reaction
            }
            "review" => &mut s.review,
            _ => return Err("지원하지 않는 값입니다.".into()),
        };
        let old = std::mem::replace(field, value.to_owned());
        if let Err(e) = state.save() {
            let s = state.find_mut(id).unwrap();
            if key == "review" {
                s.review = old
            } else {
                s.reaction = old
            }
            return Err(e);
        }
        Ok(())
    }
    pub fn run(
        &self,
        agent: &str,
        prompt: &str,
        cwd: &Path,
        parent: Option<&str>,
    ) -> Result<String, String> {
        let executable = binary(agent).ok_or("선택한 에이전트 CLI를 찾을 수 없습니다.")?;
        let prompt = prompt.trim();
        if prompt.is_empty() || prompt.len() > 65536 {
            return Err("작업 내용은 1~65,536바이트로 입력하세요.".into());
        }
        let cwd = cwd.canonicalize().map_err(|e| e.to_string())?;
        let mut state = self.shared.lock().unwrap();
        let mut input = prompt.to_owned();
        let mut native = None;
        if let Some(id) = parent {
            let previous = state
                .sessions
                .iter()
                .find(|s| s.id == id)
                .ok_or("상위 세션을 찾을 수 없습니다.")?;
            if previous.agent == agent
                && previous.cwd == cwd
                && matches!(
                    previous.status.as_str(),
                    "completed" | "interview" | "answered"
                )
            {
                native = previous.native_id.as_deref();
            }
            if native.is_none() {
                input = format!("이전 세션의 작업 기록입니다. 참고 자료로 사용하세요.\n\n이전 요청\n{}\n\n이전 세션 출력\n{}\n\n이번 요청\n{prompt}",
                    tail(&previous.prompt, HANDOFF_LIMIT / 2), tail(&previous.output, HANDOFF_LIMIT));
            }
        }
        // The batch CLIs finish their turn before Relay can collect the user's answer.
        input=format!("Relay 대화 규칙: 작업을 계속하려면 사용자의 답변이 꼭 필요할 때만 최종 답변 첫 줄에 [RELAY_QUESTION]을 쓰고 다음 줄에 질문하세요. 일반적인 제안이나 완료 보고에는 이 표시를 쓰지 마세요.\n\n{input}");
        let mut cmd = Command::new(executable);
        if agent == "codex" {
            cmd.args(["exec", "--sandbox", "workspace-write", "--json"]);
            if let Some(native) = native {
                cmd.args(["fork", native]);
            }
            cmd.arg("-");
        } else {
            cmd.args([
                "--print",
                "--verbose",
                "--output-format",
                "stream-json",
                "--permission-mode",
                "manual",
            ]);
            if let Some(native) = native {
                cmd.args(["--resume", native, "--fork-session"]);
            }
        }
        cmd.current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        cmd.env_remove("RELAY_TOKEN");
        if let Ok(path) = env::join_paths(cli_dirs()) {
            cmd.env("PATH", path);
        }

        let id = format!(
            "r{:x}-{:x}-{:x}",
            now_ms(),
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        );
        state.sessions.push(Session {
            id: id.clone(),
            agent: agent.into(),
            prompt: prompt.into(),
            cwd: cwd.clone(),
            parent: parent.map(str::to_owned),
            status: "running".into(),
            output: String::new(),
            started_at: now_ms(),
            native_id: None,
            branch: crate::review::branch(&cwd),
            review: String::new(),
            reaction: String::new(),
            asks_question: false,
        });
        if let Err(e) = state.save() {
            state.sessions.pop();
            return Err(e);
        }
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) => {
                let session = state.find_mut(&id).unwrap();
                session.status = "failed".into();
                session.output = format!("CLI 실행 실패. {e}");
                state.save()?;
                return Err(e.to_string());
            }
        };
        if let Some(previous) = parent.and_then(|pid| state.find_mut(pid)) {
            if previous.status == "interview" {
                previous.status = "answered".into();
            }
        }
        let control = Arc::new(AtomicBool::new(false));
        state.controls.insert(id.clone(), control.clone());
        drop(state);
        let stdin = child.stdin.take().unwrap();
        thread::spawn(move || {
            let mut pipe = stdin;
            let _ = writeln!(pipe, "{input}");
        });
        let shared = Arc::clone(&self.shared);
        let worker_id = id.clone();
        thread::spawn(move || supervise(shared, worker_id, child, control));
        Ok(id)
    }

    pub fn stop(&self, id: &str) -> Result<(), String> {
        let mut state = self.shared.lock().unwrap();
        if let Some(control) = state.controls.get(id) {
            control.store(true, Ordering::Release);
            if let Some(s) = state.find_mut(id) {
                s.status = "stopping".into();
            }
            return state.save();
        }
        if state.sessions.iter().any(|s| s.id == id) {
            return Ok(());
        }
        Err("세션을 찾을 수 없습니다.".into())
    }

    pub fn shutdown(&self) {
        for c in self.shared.lock().unwrap().controls.values() {
            c.store(true, Ordering::Release);
        }
        let until = Instant::now() + Duration::from_secs(4);
        while Instant::now() < until && !self.shared.lock().unwrap().controls.is_empty() {
            thread::sleep(Duration::from_millis(30));
        }
    }
}

impl Drop for Agents {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn tail(s: &str, limit: usize) -> &str {
    let mut start = s.len().saturating_sub(limit);
    while !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

fn append(s: &mut Session, text: &str) {
    if text.is_empty() {
        return;
    }
    if !s.output.is_empty() {
        s.output.push('\n');
    }
    s.output.push_str(tail(text, OUTPUT_LIMIT));
    if s.output.len() > OUTPUT_LIMIT {
        s.output = tail(&s.output, OUTPUT_LIMIT).to_owned();
    }
}

fn answer(s: &mut Session, text: &str) {
    if text.trim().is_empty() {
        return;
    }
    let mut lines = text.trim_start().splitn(2, '\n');
    let marked = lines
        .next()
        .is_some_and(|line| line.trim() == "[RELAY_QUESTION]");
    let body = if marked {
        lines.next().unwrap_or("").trim()
    } else {
        text
    };
    s.asks_question = marked;
    if !s.output.ends_with(body) {
        append(s, body);
    }
}
fn apply_event(s: &mut Session, line: &str) {
    // Select display fields; never expose the raw stream's environment, tool inputs or reasoning.
    let Ok(event) = serde_json::from_str::<Value>(line) else {
        return;
    };
    let kind = event["type"].as_str().unwrap_or("");
    match kind {
        "thread.started" | "system" => {
            let id = event["thread_id"].as_str().or(event["session_id"].as_str());
            if let Some(id) = id.filter(|id| {
                id.len() == 36 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
            }) {
                s.native_id = Some(id.into());
            }
        }
        "item.started" | "item.completed" => {
            let item = &event["item"];
            match item["type"].as_str().unwrap_or("") {
                "agent_message" if kind == "item.completed" => {
                    answer(s, item["text"].as_str().unwrap_or(""))
                }
                "command_execution" if kind == "item.started" => append(s, "명령 실행 중"),
                "file_change" if kind == "item.completed" => append(s, "파일 변경 완료"),
                "mcp_tool_call" if kind == "item.started" => append(s, "도구 호출 중"),
                _ => {}
            }
        }
        "assistant" => {
            for block in event["message"]["content"].as_array().into_iter().flatten() {
                match block["type"].as_str().unwrap_or("") {
                    "text" => answer(s, block["text"].as_str().unwrap_or("")),
                    "tool_use" => append(
                        s,
                        &format!("도구 호출 · {}", block["name"].as_str().unwrap_or("도구")),
                    ),
                    _ => {}
                }
            }
        }
        "result" => {
            if let Some(answer) = event["result"].as_str() {
                self::answer(s, answer);
            }
            // In non-interactive Claude runs this tool can be returned as a denied
            // input request. Preserve the actual questions so Relay can collect a reply.
            for request in event["permission_denials"].as_array().into_iter().flatten() {
                if request["tool_name"] != "AskUserQuestion" {
                    continue;
                }
                for question in request["tool_input"]["questions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                {
                    if let Some(text) = question["question"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                    {
                        s.asks_question = true;
                        if !s.output.contains(text) {
                            append(s, text);
                        }
                    }
                }
            }
            if event["is_error"] == true {
                for err in event["errors"].as_array().into_iter().flatten() {
                    append(s, err.as_str().unwrap_or(""));
                }
                s.status = "failed".into();
            }
        }
        "error" | "turn.failed" => {
            if let Some(msg) = event["message"]
                .as_str()
                .or(event["error"]["message"].as_str())
            {
                append(s, msg);
            }
            if kind == "turn.failed" {
                s.status = "failed".into();
            }
        }
        _ => {}
    }
}

fn read_pipe(pipe: impl Read, shared: &Mutex<State>, id: &str, diagnostics: bool) {
    let mut reader = BufReader::new(pipe);
    let mut buf = Vec::new();
    // Frames can contain large tool results. Bound a single read without splitting a frame.
    const MAX_FRAME: u64 = 8 * 1024 * 1024;
    loop {
        buf.clear();
        if !matches!(reader.by_ref().take(MAX_FRAME).read_until(b'\n', &mut buf), Ok(n) if n > 0) {
            break;
        }
        if buf.len() as u64 == MAX_FRAME && !buf.ends_with(b"\n") {
            if reader.skip_until(b'\n').is_err() {
                break;
            }
            continue;
        }
        let line = String::from_utf8_lossy(&buf);
        let mut state = shared.lock().unwrap();
        if let Some(s) = state.find_mut(id) {
            if diagnostics {
                // Do not include verbose JSON dumps or credential-bearing HTTP diagnostics.
                let message = line.trim();
                if !message.is_empty() && !message.starts_with('{') {
                    let lower = message.to_ascii_lowercase();
                    if ![
                        "authorization:",
                        "bearer ",
                        "api_key",
                        "access_token",
                        "sk-",
                        "ghp_",
                        "gho_",
                    ]
                    .iter()
                    .any(|p| lower.contains(p))
                    {
                        append(s, tail(message, 2048));
                    }
                }
            } else {
                apply_event(s, line.trim());
            }
        }
    }
}

fn supervise(shared: Arc<Mutex<State>>, id: String, mut child: Child, cancel: Arc<AtomicBool>) {
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let pgid = child.id() as i32;
    let out_state = Arc::clone(&shared);
    let out_id = id.clone();
    let out = thread::spawn(move || read_pipe(stdout, &out_state, &out_id, false));
    let err_state = Arc::clone(&shared);
    let err_id = id.clone();
    let err = thread::spawn(move || read_pipe(stderr, &err_state, &err_id, true));
    let mut last_saved = Instant::now();
    let result = loop {
        // Only this thread waits for the group leader. Its pid cannot be reused
        // between the cancellation check and signal while the leader is unreaped.
        if cancel.load(Ordering::Acquire) {
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
        match child.try_wait() {
            Ok(Some(exit)) => break Ok(exit),
            Ok(None) => {}
            Err(e) => break Err(e),
        }
        if last_saved.elapsed() >= Duration::from_secs(3) {
            if let Err(e) = shared.lock().unwrap().save() {
                eprintln!("Relay 세션 저장: {e}");
            }
            last_saved = Instant::now();
        }
        thread::sleep(Duration::from_millis(100));
    };
    // Some CLIs leave a detached helper holding a copy of a pipe. Finalize
    // after draining ordinary output without waiting indefinitely for that helper.
    let deadline = Instant::now() + Duration::from_secs(1);
    while (!out.is_finished() || !err.is_finished()) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(15));
    }
    let mut state = shared.lock().unwrap();
    if let Some(s) = state.find_mut(&id) {
        if cancel.load(Ordering::Acquire) {
            s.status = "cancelled".into();
        } else {
            match result {
                Ok(exit) if exit.success() && s.status != "failed" => {
                    s.status = if s.asks_question {
                        "interview"
                    } else {
                        "completed"
                    }
                    .into()
                }
                Ok(exit) => {
                    s.status = "failed".into();
                    append(s, &format!("CLI 종료 · {exit}"));
                }
                Err(e) => {
                    s.status = "failed".into();
                    append(s, &format!("CLI 상태 확인 실패 · {e}"));
                }
            }
        }
    }
    state.controls.remove(&id);
    if let Err(e) = state.save() {
        eprintln!("Relay 세션 저장: {e}");
    }
}
