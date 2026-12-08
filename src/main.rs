mod agents;
mod projects;
mod package;
mod review;

use agents::Agents;
use projects::{preview, Project};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    env,
    ffi::{CStr, CString},
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};
use tiny_http::{Header, Method, Request, Response, Server};
use url::Url;

static EXIT_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
extern "C" fn request_exit(_: libc::c_int) {
    EXIT_REQUESTED.store(true, std::sync::atomic::Ordering::Relaxed);
}
static JOBS: OnceLock<Arc<Agents>> = OnceLock::new();
#[no_mangle]
pub extern "C" fn relay_shutdown() {
    if let Some(jobs) = JOBS.get() {
        jobs.shutdown();
    }
}
#[cfg(target_os = "macos")]
extern "C" {
    fn relay_window(url: *const libc::c_char, theme: libc::c_int);
    fn relay_set_theme(theme: libc::c_int);
    fn relay_browser(url: *const libc::c_char);
    fn relay_pick_folder() -> *mut libc::c_char;
}
type Result<T> = std::result::Result<T, String>;
struct App {
    project: Mutex<Project>,
    theme: Mutex<String>,
    theme_path: PathBuf,
    jobs: Arc<Agents>,
    token: String,
    host: String,
    native: bool,
    quotas: Mutex<Option<(Instant, Value)>>,
}
fn theme_id(theme: &str) -> Option<i32> {
    match theme {
        "system" => Some(0),
        "light" => Some(1),
        "dark" => Some(2),
        _ => None,
    }
}
fn header<'a>(r: &'a Request, name: &str) -> Option<&'a str> {
    r.headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str())
}
fn send(r: Request, code: u16, mime: &str, data: Vec<u8>) {
    let mut res = Response::from_data(data).with_status_code(code);
    for (k,v) in [("Content-Type",mime),("Cache-Control","no-store"),("X-Content-Type-Options","nosniff"),
        ("Referrer-Policy","no-referrer"),("Content-Security-Policy","default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; form-action 'none'; base-uri 'none'")]{
        res.add_header(Header::from_bytes(k,v).unwrap());
    }
    let _ = r.respond(res);
}
fn fail(r: Request, code: u16, s: &str) {
    send(
        r,
        code,
        "application/json; charset=utf-8",
        json!({"error":s}).to_string().into_bytes(),
    )
}
fn arg<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v.get(k)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{k} 필드가 필요합니다."))
}

fn quotas(app: &App) -> Value {
    let mut cached = app.quotas.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, value)) = &*cached {
        if at.elapsed() < Duration::from_secs(120) {
            return value.clone();
        }
    }
    let script = concat!(
        include_str!("../integrations/weekly_limits.py"),
        "\nprint(json.dumps({'Codex':read_codex(), 'Claude Code':read_claude()}))"
    );
    let value = Command::new("/usr/bin/python3")
        .args(["-c", script])
        .output()
        .ok()
        .filter(|r| r.status.success())
        .and_then(|r| serde_json::from_slice(&r.stdout).ok())
        .unwrap_or(json!({}));
    *cached = Some((Instant::now(), value.clone()));
    value
}
fn open_browser(raw: &str, native: bool) -> Result<()> {
    let u = Url::parse(raw.trim()).map_err(|_| "http 또는 https 주소를 입력하세요.")?;
    if !matches!(u.scheme(), "http" | "https")
        || u.host_str().is_none()
        || !u.username().is_empty()
        || u.password().is_some()
    {
        return Err("http 또는 https 웹 주소를 입력하세요.".into());
    }
    #[cfg(target_os = "macos")]
    if native {
        let c = CString::new(u.as_str()).map_err(|e| e.to_string())?;
        unsafe { relay_browser(c.as_ptr()) };
        return Ok(());
    }
    let status = Command::new(if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    })
    .arg(u.as_str())
    .status()
    .map_err(|e| e.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err("웹 브라우저를 열 수 없습니다.".into())
    }
}

fn pick_folder(native: bool) -> Result<Option<PathBuf>> {
    #[cfg(target_os = "macos")]
    if native {
        let p = unsafe { relay_pick_folder() };
        if p.is_null() {
            return Ok(None);
        }
        let path = PathBuf::from(unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned());
        unsafe { libc::free(p.cast()) };
        return Ok(Some(path));
    }
    Err("웹 모드에서는 프로젝트 폴더 경로를 입력하세요.".into())
}

fn api(
    method: &Method,
    route: &str,
    q: &HashMap<String, String>,
    data: &Value,
    app: &App,
) -> Result<Value> {
    let project = || {
        app.project
            .lock()
            .map_err(|_| "프로젝트 정보를 읽을 수 없습니다.".to_string())
    };
    match (method, route) {
        (&Method::Get, "/api/state") => {
            let p = project()?;
            let trees = p.trees();
            let history = app.jobs.list();
            let sessions: Vec<_> = history
                .as_array()
                .into_iter()
                .flatten()
                .filter(|s| trees.iter().any(|w| w["path"] == s["cwd"]))
                .collect();
            Ok(
                json!({"project":p.root,"branch":p.branch(),"worktrees":trees,"sessions":sessions,"providers":agents::providers(),"native":app.native}),
            )
        }
        (&Method::Post, "/api/theme") => {
            let mode = arg(data, "mode")?;
            let _id = theme_id(mode).ok_or("지원하지 않는 화면 모드입니다.")?;
            let mut theme = app.theme.lock().map_err(|_| "화면 설정을 열 수 없습니다.")?;
            let tmp = app.theme_path.with_extension("tmp");
            fs::write(&tmp, mode).and_then(|_| fs::rename(tmp, &app.theme_path))
                .map_err(|e| format!("화면 설정을 저장하지 못했습니다. {e}"))?;
            *theme = mode.to_owned();
            #[cfg(target_os = "macos")]
            if app.native { unsafe { relay_set_theme(_id) }; }
            Ok(json!({"mode":mode}))
        }
        (&Method::Get, "/api/weekly-limits") => Ok(quotas(app)),
        (&Method::Post, "/api/project") => {
            let mut p = project()?;
            p.open(Path::new(arg(data, "path")?))?;
            Ok(json!({"ok":true,"project":p.root}))
        }
        (&Method::Post, "/api/choose-project") => {
            if let Some(path) = pick_folder(app.native)? {
                let mut p = project()?;
                p.open(&path)?;
                Ok(json!({"ok":true,"project":p.root}))
            } else {
                Ok(json!({"ok":true,"cancelled":true}))
            }
        }
        (&Method::Post, "/api/worktrees") => project()?.create(arg(data, "branch")?),
        (&Method::Get, "/api/relay-package") => package::preview(q.get("path").map(String::as_str).unwrap_or("")),
        (&Method::Get, "/api/files") => {
            let cwd = project()?.allowed_dir(q.get("cwd").map(String::as_str).unwrap_or(""))?;
            preview(&cwd, q.get("path").map(String::as_str).unwrap_or(""))
        }
        (&Method::Post, "/api/run") => {
            let cwd = project()?.allowed_dir(arg(data, "cwd")?)?;
            let id = app.jobs.run(
                arg(data, "agent")?,
                arg(data, "prompt")?,
                &cwd,
                data.get("parent").and_then(Value::as_str),
            )?;
            Ok(json!({"ok":true,"id":id}))
        }
        (&Method::Post, "/api/session-meta") => {
            let id=arg(data,"id")?;
            let (cwd,branch)=app.jobs.location(id)?;
            let _scope=project()?.allowed_dir(cwd.to_str().ok_or("작업 경로 오류")?)?;
            let key=arg(data,"key")?;
            let value=match key {
                "review" => match data.get("value").and_then(Value::as_str) {
                    Some("") => String::new(),
                    raw => review::resolve(&cwd,branch.as_deref(),raw)?,
                },
                "reaction" => arg(data,"value")?.to_string(),
                _ => return Err("지원하지 않는 세션 설정입니다.".into()),
            };
            app.jobs.annotate(id,key,&value)?;
            Ok(json!({"ok":true,"value":value}))
        }
        (&Method::Post, "/api/stop") => {
            app.jobs.stop(arg(data, "id")?)?;
            Ok(json!({"ok":true}))
        }
        (&Method::Post, "/api/browser") => {
            open_browser(arg(data, "url")?, app.native)?;
            Ok(json!({"ok":true}))
        }
        _ => Err("지원하지 않는 요청입니다.".into()),
    }
}
fn http(mut r: Request, app: &App) {
    if header(&r, "host") != Some(&app.host) {
        return fail(r, 403, "로컬 IDE 주소로 접속하세요.");
    }
    let (route, query) = r.url().split_once('?').unwrap_or((r.url(), ""));
    let route = route.to_owned();
    let query = url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect();
    if r.method() == &Method::Get && route == "/" {
        return send(
            r,
            200,
            "text/html; charset=utf-8",
            include_str!("../ui/index.html").replace("/* RELAY_MACOS_THEME */", include_str!("../ui/macos.css"))
                .replace("__RELAY_THEME__", &*app.theme.lock().unwrap_or_else(|e| e.into_inner()))
                .replace("__RELAY_TOKEN__", &app.token)
                .into_bytes(),
        );
    }
    if !route.starts_with("/api/") {
        return fail(r, 404, "페이지가 없습니다.");
    }
    if header(&r, "X-Relay-Token") != Some(&app.token) {
        return fail(r, 403, "Relay 창을 새로 열어 주세요.");
    }
    if let Some(origin) = header(&r, "origin") {
        if origin != format!("http://{}", app.host) {
            return fail(r, 403, "허용되지 않은 출처입니다.");
        }
    }
    let data = if r.method() == &Method::Post {
        if !header(&r, "content-type")
            .unwrap_or("")
            .starts_with("application/json")
        {
            return fail(r, 415, "JSON 본문이 필요합니다.");
        }
        let mut b = vec![];
        if r.as_reader().take(131073).read_to_end(&mut b).is_err() || b.len() > 131072 {
            return fail(r, 413, "요청이 너무 큽니다.");
        }
        match serde_json::from_slice(&b) {
            Ok(v) => v,
            Err(_) => return fail(r, 400, "JSON 본문을 확인하세요."),
        }
    } else {
        Value::Null
    };
    match api(r.method(), &route, &query, &data, app) {
        Ok(v) => send(
            r,
            200,
            "application/json; charset=utf-8",
            v.to_string().into_bytes(),
        ),
        Err(s) => fail(r, 400, &s),
    }
}

fn start() -> Result<()> {
    let mut args = env::args().skip(1);
    let mut requested = None;
    let mut serve = false;
    let mut port = 0u16;
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--project" => {
                requested = Some(PathBuf::from(
                    args.next().ok_or("--project 폴더 경로 필요")?,
                ))
            }
            "--serve" => serve = true,
            "--port" => {
                port = args
                    .next()
                    .ok_or("--port 번호 필요")?
                    .parse()
                    .map_err(|_| "포트 번호 오류")?
            }
            "--help" | "-h" => {
                println!("Relay [--project PATH] [--serve] [--port PORT]");
                return Ok(());
            }
            _ if flag.starts_with("-psn_") => {}
            _ => return Err(format!("알 수 없는 인수 {flag}")),
        }
    }
    let home = PathBuf::from(env::var_os("HOME").ok_or("홈 폴더를 찾지 못했습니다.")?);
    let store = env::var_os("RELAY_IDE_DATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join("Library/Application Support/Relay IDE"));
    fs::create_dir_all(&store).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&store, fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
    }
    use std::os::fd::AsRawFd;
    let instance = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(store.join("instance.lock"))
        .map_err(|e| e.to_string())?;
    if unsafe { libc::flock(instance.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err("같은 데이터 폴더를 사용하는 Relay가 이미 실행 중입니다.".into());
    }
    let p = Project::new(store.clone(), requested.as_deref())?;
    let jobs = Arc::new(Agents::new(store.join("history")));
    let _ = JOBS.set(jobs.clone());
    let mut random = [0u8; 32];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut random))
        .map_err(|e| e.to_string())?;
    let server = Server::http(("127.0.0.1", port)).map_err(|e| e.to_string())?;
    let addr = server.server_addr().to_ip().ok_or("로컬 포트 할당 오류")?;
    let native = cfg!(target_os = "macos") && !serve;
    let theme_path = store.join("appearance");
    let theme = fs::read_to_string(&theme_path).ok().filter(|t| theme_id(t).is_some())
        .unwrap_or_else(|| "system".to_owned());
    let _initial_theme = theme_id(&theme).unwrap_or(0);
    let app = Arc::new(App {
        theme_path,
        theme: Mutex::new(theme),
        project: Mutex::new(p),
        jobs,
        token: random.iter().map(|c| format!("{c:02x}")).collect(),
        host: addr.to_string(),
        native,
        quotas: Mutex::new(None),
    });
    let url = format!("http://{addr}/");
    println!("Relay {url}");
    let srv = Arc::new(server);
    for _ in 0..8 {
        let srv = srv.clone();
        let app = app.clone();
        thread::spawn(move || {
            for r in srv.incoming_requests() {
                http(r, &app)
            }
        });
    }
    if native {
        #[cfg(target_os = "macos")]
        {
            let u = CString::new(url).unwrap();
            unsafe { relay_window(u.as_ptr(), _initial_theme) };
        }
    } else {
        unsafe {
            libc::signal(libc::SIGINT, request_exit as *const () as libc::sighandler_t);
            libc::signal(libc::SIGTERM, request_exit as *const () as libc::sighandler_t);
        }
        while !EXIT_REQUESTED.load(std::sync::atomic::Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(100));
        }
    }
    relay_shutdown();
    Ok(())
}
fn main() {
    if let Err(e) = start() {
        eprintln!("Relay: {e}");
        std::process::exit(1)
    }
}
