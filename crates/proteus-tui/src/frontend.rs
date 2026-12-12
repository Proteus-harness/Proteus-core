//! Start the native OpenCode v2 frontend against our loopback adapter.
//! The calling CLI owns both processes, the PTY, and their shutdown.
//! Never log the resulting Command: its environment contains a one-use password.
use std::{
    env, fs,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail, ensure};

fn executable(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    true
}

fn binary() -> Result<PathBuf> {
    if let Some(override_path) = env::var_os("PROTEUS_TUI_CLIENT") {
        let path = PathBuf::from(override_path);
        ensure!(
            executable(&path),
            "PROTEUS_TUI_CLIENT должен указывать на исполняемый файл нативного клиента proteus-tui"
        );
        return std::path::absolute(path).context("путь к PROTEUS_TUI_CLIENT");
    }

    let exe = env::current_exe().context("путь к proteus")?;
    let suffix = env::consts::EXE_SUFFIX;
    let names = ["proteus-tui", "opencode-tui", "opencode-native"];
    if let Some(bin) = exe.parent() {
        for name in names {
            let path = bin.join(format!("{name}{suffix}"));
            if executable(&path) {
                return Ok(path);
            }
        }
    }
    // Empty and relative PATH entries point into the user's working tree.
    // The resolved executable receives the adapter password, so never pick
    // up a project file through such an entry.
    if let Some(path) = env::var_os("PATH") {
        for dir in env::split_paths(&path).filter(|dir| dir.is_absolute()) {
            for name in names {
                let candidate = dir.join(format!("{name}{suffix}"));
                if executable(&candidate) {
                    return Ok(candidate);
                }
            }
        }
    }
    bail!(
        "Не найден нативный клиент proteus-tui. Положите его рядом с proteus, добавьте в PATH или укажите путь в PROTEUS_TUI_CLIENT"
    )
}

fn state_root() -> Result<PathBuf> {
    let absolute = |name: &str| {
        env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let root = absolute("XDG_STATE_HOME")
        .or_else(|| absolute("LOCALAPPDATA"))
        .or_else(|| absolute("HOME").map(|home| home.join(".local/state")))
        .context(
            "для состояния терминала нужен абсолютный путь XDG_STATE_HOME, LOCALAPPDATA или HOME",
        )?;
    Ok(root.join("Proteus-harness/tui"))
}

pub(crate) fn private_dir(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .recursive(true)
        .create(path)
        .with_context(|| format!("подготовка папки интерфейса {}", path.display()))?;
    let meta = fs::symlink_metadata(path)?;
    ensure!(meta.is_dir(), "нужна отдельная папка интерфейса без ссылок");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            meta.permissions().mode() & 0o077 == 0,
            "закройте доступ другим пользователям к папке {}",
            path.display()
        );
    }
    Ok(())
}

// A stable namespace for the UI's own tab and preference files, never a
// session ID, authorization check or lookup key for the Core adapter.
pub(crate) fn workspace(cwd: &Path) -> Result<PathBuf> {
    let cwd = cwd.canonicalize().context("папка проекта для терминала")?;
    ensure!(cwd.is_dir(), "путь проекта должен вести в папку");
    let root = workspace_slot(&cwd)?;
    private_dir(&state_root()?)?;
    private_dir(&root)?;
    Ok(root)
}

// Listing other projects must not open their workspaces or create UI files.
pub(crate) fn workspace_slot(cwd: &Path) -> Result<PathBuf> {
    let key = cwd
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf29ce484222325_u64, |hash, &byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
        });
    Ok(state_root()?.join(format!("v2-{key:016x}")))
}

pub(crate) fn command(
    addr: SocketAddr,
    password: &str,
    cwd: &Path,
    resume: Option<&str>,
) -> Result<Command> {
    ensure!(
        addr.ip() == Ipv4Addr::LOCALHOST && addr.port() != 0,
        "интерфейс должен подключаться к локальному адаптеру на 127.0.0.1"
    );
    ensure!(
        !password.is_empty() && password.bytes().all(|b| b.is_ascii_graphic()),
        "неверный одноразовый пароль адаптера"
    );
    if let Some(id) = resume {
        ensure!(
            !id.is_empty()
                && !id.starts_with('-')
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
            "неверный идентификатор чата"
        );
    }

    let bin = binary()?;
    let root = workspace(cwd)?;
    let home = root.join("home");
    let work = root.join("work");
    let config = home.join("config");
    let temp = root.join("tmp");
    let runtime = root.join("runtime");
    for dir in [&home, &work, &config, &temp, &runtime] {
        private_dir(dir)?;
    }
    // --no-plugins is also understood by the stock Rust opencode-native.
    // A separate working directory keeps local project settings and themes
    // apart from the UI. The adapter reports the actual Core project.
    let mut cmd = Command::new(bin);
    cmd.current_dir(&work)
        .env_clear()
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("TMPDIR", &temp)
        .env("OPENCODE_CONFIG_DIR", config.join("opencode"))
        .env("OPENCODE_CLIENT", "proteus")
        .env("OPENCODE_CLI_NAME", "proteus tui")
        .env("OPENCODE_TUI_CHANNEL", "proteus")
        .env("OPENCODE_PLUGIN_JS", "0")
        .env("OPENCODE_PLUGIN_SCRIPT", "0")
        .env("OPENCODE_PASSWORD", password)
        .args(["--server", &format!("http://{addr}"), "--no-plugins"]);
    for name in [
        "TERM",
        "COLORTERM",
        "TERM_PROGRAM",
        "TERM_PROGRAM_VERSION",
        "PROTEUS_TUI_PIXEL_SCROLL",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "NO_COLOR",
        "FORCE_COLOR",
        "TZ",
    ] {
        if let Some(value) = env::var_os(name) {
            cmd.env(name, value);
        }
    }
    #[cfg(unix)]
    cmd.env("PATH", "/usr/bin:/bin").env("SHELL", "/bin/sh");
    #[cfg(windows)]
    {
        cmd.env("USERPROFILE", &home)
            .env("APPDATA", &config)
            .env("LOCALAPPDATA", home.join("data"))
            .env("TEMP", &temp)
            .env("TMP", &temp);
        if let Some(windows) = env::var_os("SystemRoot") {
            cmd.env("SystemRoot", &windows)
                .env("PATH", PathBuf::from(windows).join("System32"));
        }
    }
    if let Some(id) = resume {
        cmd.args(["--session", id]);
    }
    Ok(cmd)
}
