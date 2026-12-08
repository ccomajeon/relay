use serde_json::{json, Value};
use std::{
    collections::hash_map::DefaultHasher,
    fs,
    hash::{Hash, Hasher},
    io::Read,
    path::{Component, Path, PathBuf},
    process::Command,
};

type Result<T> = std::result::Result<T, String>;

fn git(path: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
    }
    Ok(out.stdout)
}
fn text(path: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8_lossy(&git(path, args)?)
        .trim_end()
        .to_owned())
}
fn canonical(path: &Path) -> Result<PathBuf> {
    path.canonicalize().map_err(|e| e.to_string())
}

pub struct Project {
    pub root: PathBuf,
    store: PathBuf,
}
impl Project {
    pub fn new(store: PathBuf, requested: Option<&Path>) -> Result<Self> {
        fs::create_dir_all(&store).map_err(|e| e.to_string())?;
        let saved = fs::read_to_string(store.join("project"))
            .ok()
            .map(PathBuf::from);
        let default = store.join("시작 프로젝트");
        let root = if let Some(p) = requested {
            canonical(p)?
        } else if let Some(s) = saved.filter(|p| p.is_dir()) {
            canonical(&s)?
        } else {
            fs::create_dir_all(&default).map_err(|e| e.to_string())?;
            if !default.join(".git").exists() {
                git(&default, &["init", "-b", "main"])?;
            }
            if text(&default, &["rev-parse", "--verify", "HEAD"]).is_err() {
                let readme = default.join("README.md");
                if !readme.exists() {
                    fs::write(&readme,"# Relay 시작 프로젝트\n\n이 Git 저장소에서 워크트리를 만들고 Claude 또는 Codex에게 작업을 맡겨 보세요.\n프로젝트 열기에서 기존 저장소를 선택할 수 있습니다.\n").map_err(|e|e.to_string())?;
                }
                git(&default, &["add", "--", "README.md"])?;
                git(
                    &default,
                    &[
                        "-c",
                        "user.name=Relay",
                        "-c",
                        "user.email=relay@localhost",
                        "-c",
                        "commit.gpgSign=false",
                        "-c",
                        "core.hooksPath=/dev/null",
                        "commit",
                        "--only",
                        "-m",
                        "Relay 시작 프로젝트",
                        "--",
                        "README.md",
                    ],
                )?;
            }
            default
        };
        let mut p = Self {
            root: root.clone(),
            store,
        };
        p.open(&root)?;
        Ok(p)
    }
    pub fn open(&mut self, path: &Path) -> Result<()> {
        let mut root = canonical(path)?;
        if !root.is_dir() {
            return Err("프로젝트 폴더를 선택하세요.".into());
        }
        if let Ok(top) = text(&root, &["rev-parse", "--show-toplevel"]) {
            root = canonical(Path::new(&top))?;
        }
        let temp = self.store.join("project.tmp");
        fs::write(&temp, root.as_os_str().as_encoded_bytes())
            .and_then(|_| fs::rename(temp, self.store.join("project")))
            .map_err(|e| e.to_string())?;
        self.root = root;
        Ok(())
    }
    pub fn branch(&self) -> String {
        text(&self.root, &["symbolic-ref", "--short", "HEAD"])
            .or_else(|_| text(&self.root, &["rev-parse", "--short", "HEAD"]))
            .unwrap_or_default()
    }
    pub fn trees(&self) -> Vec<Value> {
        let Ok(raw) = git(&self.root, &["worktree", "list", "--porcelain", "-z"]) else {
            return vec![json!({"path":self.root,"branch":""})];
        };
        let mut trees = vec![];
        let mut path = String::new();
        let mut branch = String::new();
        for part in raw.split(|&b| b == 0) {
            let line = String::from_utf8_lossy(part);
            if let Some(p) = line.strip_prefix("worktree ") {
                path = p.to_string();
                branch.clear();
            } else if let Some(b) = line.strip_prefix("branch refs/heads/") {
                branch = b.to_string();
            } else if line == "detached" {
                branch = "detached HEAD".into();
            } else if line.is_empty() && !path.is_empty() {
                trees.push(json!({"path":path,"branch":branch}));
                path.clear();
            }
        }
        trees
    }
    pub fn allowed_dir(&self, raw: &str) -> Result<PathBuf> {
        if raw.is_empty() {
            return Ok(self.root.clone());
        }
        let cwd = canonical(Path::new(raw))?;
        if cwd == self.root
            || self
                .trees()
                .iter()
                .filter_map(|t| t["path"].as_str())
                .any(|p| Path::new(p) == cwd)
        {
            Ok(cwd)
        } else {
            Err("현재 프로젝트의 워크트리를 선택하세요.".into())
        }
    }
    pub fn create(&self, name: &str) -> Result<Value> {
        let name = name.trim();
        if name.len() > 180 || name.starts_with('-') || name.is_empty() {
            return Err("유효한 브랜치 이름을 입력하세요.".into());
        }
        git(&self.root, &["check-ref-format", "--branch", name])?;
        git(&self.root, &["rev-parse", "--verify", "HEAD"])?;
        let common = text(
            &self.root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        let mut hasher = DefaultHasher::new();
        common.hash(&mut hasher);
        let repo = hasher.finish();
        let mut hasher = DefaultHasher::new();
        name.hash(&mut hasher);
        let suffix = name.rsplit('/').next().unwrap_or("branch");
        let path = self
            .store
            .join("worktrees")
            .join(format!("{repo:016x}"))
            .join(format!("{suffix}-{:08x}", hasher.finish() as u32));
        fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        git(
            &self.root,
            &[
                "worktree",
                "add",
                "-b",
                name,
                "--",
                path.to_str().ok_or("워크트리 경로 인코딩 오류")?,
                "HEAD",
            ],
        )?;
        Ok(json!({"ok":true,"path":path,"branch":name}))
    }
}

pub fn preview(root: &Path, rel: &str) -> Result<Value> {
    let rel = Path::new(rel);
    if rel
        .components()
        .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
        || rel.components().any(|c| c.as_os_str() == ".git")
    {
        return Err("프로젝트 내부의 소스를 선택하세요.".into());
    }
    let target = canonical(&root.join(rel))?;
    if !target.starts_with(root)
        || target
            .strip_prefix(root)
            .unwrap()
            .components()
            .any(|c| c.as_os_str() == ".git")
    {
        return Err("프로젝트 경계 밖의 파일입니다.".into());
    }
    if target.is_dir() {
        let mut entries = Vec::new();
        for e in fs::read_dir(&target).map_err(|e| e.to_string())?.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name == ".git" {
                continue;
            }
            let Ok(meta) = e.file_type() else { continue };
            let (dir, file) = if meta.is_symlink() {
                let Ok(real) = canonical(&e.path()) else {
                    continue;
                };
                if !real.starts_with(root) {
                    continue;
                }
                (real.is_dir(), real.is_file())
            } else {
                (meta.is_dir(), meta.is_file())
            };
            if !dir && !file {
                continue;
            }
            entries.push((
                !dir,
                name.clone(),
                json!({"name":name,"path":rel.join(&name),"dir":dir}),
            ));
        }
        entries.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
        return Ok(json!({"entries":entries.into_iter().map(|e|e.2).collect::<Vec<_>>()}));
    }
    if !target.is_file() {
        return Err("일반 소스 파일을 선택하세요.".into());
    }
    const MAX: usize = 256 * 1024;
    let mut bytes = vec![];
    fs::File::open(&target)
        .map_err(|e| e.to_string())?
        .take((MAX + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    let truncated = bytes.len() > MAX;
    bytes.truncate(MAX);
    if bytes.contains(&0) {
        return Err("바이너리 파일은 소스 미리보기를 지원하지 않습니다.".into());
    }
    let content = match std::str::from_utf8(&bytes) {
        Ok(s) => s,
        Err(e) if truncated && e.error_len().is_none() => {
            std::str::from_utf8(&bytes[..e.valid_up_to()]).unwrap()
        }
        Err(_) => return Err("UTF-8 텍스트 파일을 선택하세요.".into()),
    };
    Ok(json!({"path":rel,"text":content,"truncated":truncated}))
}
