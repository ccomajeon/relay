//! Read-only review discovery. A review is attached only after its repository matches.
use std::{
    io::Read,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use url::Url;

pub fn branch(cwd: &Path) -> Option<String> {
    git(cwd, &["symbolic-ref", "--short", "HEAD"])
}
fn git(cwd: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}
struct Repository {
    host: String,
    path: String,
    web: Url,
}
fn repository(cwd: &Path, branch: &str) -> Result<Repository, String> {
    let remote = git(
        cwd,
        &["config", "--get", &format!("branch.{branch}.remote")],
    )
    .filter(|r| r != ".")
    .unwrap_or_else(|| "origin".into());
    let raw = git(cwd, &["remote", "get-url", "--", &remote])
        .ok_or("Git 원격 저장소를 찾지 못했습니다.")?;
    let url = if raw.contains("://") {
        Url::parse(&raw).ok()
    } else {
        raw.split_once(':')
            .and_then(|(host, path)| Url::parse(&format!("ssh://{host}/{path}")).ok())
    }
    .filter(|u| matches!(u.scheme(), "ssh" | "https" | "http" | "git"))
    .ok_or("지원하는 Git 원격 주소가 아닙니다.")?;
    let host = url.host_str().ok_or("원격 호스트가 없습니다.")?.to_owned();
    let path = url
        .path()
        .trim_matches('/')
        .trim_end_matches(".git")
        .to_owned();
    if !path.contains('/') {
        return Err("원격 프로젝트 경로가 없습니다.".into());
    }
    let mut web = Url::parse("https://localhost").unwrap();
    web.set_host(Some(&host)).map_err(|_| "원격 호스트 오류")?;
    if matches!(url.scheme(), "http" | "https") {
        web.set_scheme(url.scheme()).map_err(|_| "원격 주소 오류")?;
        web.set_port(url.port()).map_err(|_| "원격 포트 오류")?;
    }
    web.set_path(&path);
    Ok(Repository { host, path, web })
}
fn validated(repo: &Repository, raw: &str) -> Result<String, String> {
    let url = Url::parse(raw.trim()).map_err(|_| "MR 또는 PR의 전체 주소를 입력하세요.")?;
    let same = matches!(url.scheme(), "http" | "https")
        && url.host_str() == Some(repo.host.as_str())
        && url.port() == repo.web.port()
        && url.username().is_empty()
        && url.password().is_none();
    let tail = url
        .path()
        .trim_end_matches('/')
        .strip_prefix(&format!("/{}/", repo.path))
        .unwrap_or("");
    let id = tail
        .strip_prefix("-/merge_requests/")
        .or_else(|| tail.strip_prefix("pull/"))
        .unwrap_or("");
    if !same || id.is_empty() || !id.bytes().all(|c| c.is_ascii_digit()) {
        return Err("현재 원격 저장소의 MR 또는 PR 주소를 입력하세요.".into());
    }
    let mut link = url;
    link.set_query(None);
    link.set_fragment(None);
    Ok(link.to_string())
}
pub fn resolve(
    cwd: &Path,
    saved_branch: Option<&str>,
    raw: Option<&str>,
) -> Result<String, String> {
    let branch = saved_branch
        .map(str::to_owned)
        .or_else(|| branch(cwd))
        .unwrap_or_default();
    let repo = repository(cwd, &branch)?;
    if let Some(raw) = raw {
        return validated(&repo, raw);
    }
    if branch.is_empty() {
        return Err("브랜치가 없습니다. 주소를 직접 입력하세요.".into());
    }
    let github = repo.host == "github.com";
    let cli = if github { "gh" } else { "glab" };
    let mut cmd = Command::new(
        crate::agents::cli_dirs()
            .iter()
            .map(|d| d.join(cli))
            .find(|p| p.is_file())
            .ok_or(format!("{cli}를 찾지 못했습니다. 주소를 직접 입력하세요."))?,
    );
    if github {
        cmd.args([
            "pr",
            "view",
            "--repo",
            repo.web.as_str(),
            "--json",
            "url",
            "--",
            &branch,
        ]);
    } else {
        cmd.args([
            "mr",
            "view",
            "--repo",
            repo.web.as_str(),
            "--output",
            "json",
            "--",
            &branch,
        ]);
    }
    let mut child = cmd
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GH_PROMPT_DISABLED", "1")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| format!("{cli} 실행 실패"))?;
    let mut pipe = child.stdout.take().unwrap();
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        pipe.by_ref()
            .take(4 * 1024 * 1024)
            .read_to_end(&mut buf)
            .map(|_| buf)
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(exit) = child.try_wait().map_err(|e| e.to_string())? {
            break exit;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err("리뷰 조회 시간이 초과되었습니다. 주소를 직접 입력할 수 있습니다.".into());
        }
        thread::sleep(Duration::from_millis(50));
    };
    if !status.success() {
        return Err(format!(
            "브랜치의 리뷰를 조회하지 못했습니다. {cli} 로그인과 MR/PR 유무를 확인하세요."
        ));
    }
    let bytes = reader
        .join()
        .map_err(|_| "리뷰 응답 오류")?
        .map_err(|e| e.to_string())?;
    let data: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| "리뷰 응답을 읽지 못했습니다.")?;
    validated(
        &repo,
        data[if github { "url" } else { "web_url" }]
            .as_str()
            .ok_or("리뷰 주소가 없습니다.")?,
    )
}
