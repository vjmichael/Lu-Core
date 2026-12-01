//! The WSL2 sandbox (Lu IDE phase 6, IDE-03 with the owner's answers of
//! 2026-11-30): one dedicated distro, `lu-sandbox`, where AI-written code
//! is built and run, isolated from Windows.
//!
//! - Lu never touches the user's other distros, never edits the global
//!   `.wslconfig` and never calls `wsl --shutdown`.
//! - Inside, Windows drives are not mounted and Windows programs cannot be
//!   started (`/etc/wsl.conf` of this distro only). Commands run as the
//!   unprivileged user `lu`, with no sudo; only Lu's own setup and install
//!   steps run as root, never AI-run code.
//! - Each command runs through a launcher in its own control group, so a
//!   timeout or Stop ends every process it started (`launch.sh`,
//!   `kill.sh`); leftovers are ended at the next start (`reconcile.sh`).
//! - Project files live inside the distro (decision D1); Windows reaches
//!   them live through `\\wsl.localhost\lu-sandbox\...`.
//!
//! Honest limits, also shown to the user: WSL2 is a light virtual machine,
//! not a hardened boundary against deliberately hostile code, and the
//! sandbox has network access (owner answer Q2).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};

use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};

/// The owner's names (IDE-03 Q6).
pub const DISTRO: &str = "lu-sandbox";
pub const USER: &str = "lu";

/// The base image (owner answers IDE-03 Q4 and 2026-11-30: the same
/// Ubuntu LTS release as the owner's own distro, fresh from Canonical).
pub const IMAGE_FILE: &str = "ubuntu-26.04.1-wsl-amd64.wsl";
pub const IMAGE_URL: &str = "https://releases.ubuntu.com/26.04/ubuntu-26.04.1-wsl-amd64.wsl";
pub const IMAGE_SHA256: &str = "48d56724b5c8e60f24893e83e73bbb58c60b3ca22fba3da977075420acd54104";
pub const IMAGE_BYTES: u64 = 418_495_746;

/// Below this much free space in the sandbox, builds are refused.
pub const MIN_FREE_MIB: u64 = 5 * 1024;

const LAUNCH: &str = include_str!("sandbox/launch.sh");
const KILL: &str = include_str!("sandbox/kill.sh");
const RECONCILE: &str = include_str!("sandbox/reconcile.sh");

/// Where the launcher, kill and reconcile scripts live inside the distro.
pub const LIB: &str = "/usr/local/lib/lu-ide";

/// Official sources the sandbox installs from (IDE-03 section 5.2).
pub const SOURCES: &[&str] = &["archive.ubuntu.com", "security.ubuntu.com", "astral.sh (uv)", "sh.rustup.rs and static.rust-lang.org (Rust)"];

#[derive(Debug)]
pub enum SandboxError {
    NoWsl(String),
    Wsl(String),
    Io(String),
    Download(String),
    Db(String),
    /// The isolation check failed: nothing may run in it.
    Unsafe(String),
}
impl std::fmt::Display for SandboxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoWsl(e) => write!(f, "WSL is not available: {e}"),
            Self::Wsl(e) => write!(f, "{e}"),
            Self::Io(e) => write!(f, "{e}"),
            Self::Download(e) => write!(f, "the download failed: {e}"),
            Self::Db(e) => write!(f, "database: {e}"),
            Self::Unsafe(e) => write!(f, "the sandbox is not isolated ({e}); nothing will run in it"),
        }
    }
}
impl From<std::io::Error> for SandboxError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}
impl From<rusqlite::Error> for SandboxError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Db(e.to_string())
    }
}
type R<T> = Result<T, SandboxError>;

// ---------------------------------------------------------------- distros the runner routes into

static ROUTED: RwLock<Vec<String>> = RwLock::new(Vec::new());

/// Distros whose folders the command runner routes into (through the
/// launcher) instead of running PowerShell on Windows.
pub fn route_distro(name: &str) {
    if let Ok(mut r) = ROUTED.write() {
        if !r.iter().any(|d| d.eq_ignore_ascii_case(name)) {
            r.push(name.to_owned());
        }
    }
}
pub fn unroute_distro(name: &str) {
    if let Ok(mut r) = ROUTED.write() {
        r.retain(|d| !d.eq_ignore_ascii_case(name));
    }
}

static BLOCKED: RwLock<Vec<(String, String)>> = RwLock::new(Vec::new());

/// Refuse commands in a distro (failed isolation check, disk too low),
/// with the reason shown to the user and the model. Commands are never
/// moved to Windows instead.
pub fn block_distro(name: &str, reason: &str) {
    if let Ok(mut b) = BLOCKED.write() {
        b.retain(|(d, _)| !d.eq_ignore_ascii_case(name));
        b.push((name.to_owned(), reason.to_owned()));
    }
}
pub fn unblock_distro(name: &str) {
    if let Ok(mut b) = BLOCKED.write() {
        b.retain(|(d, _)| !d.eq_ignore_ascii_case(name));
    }
}
/// Why commands in a distro are refused, if they are.
pub fn blocked(name: &str) -> Option<String> {
    BLOCKED.read().ok()?.iter().find(|(d, _)| d.eq_ignore_ascii_case(name)).map(|(_, r)| r.clone())
}

/// A Windows path into a WSL distro, split: (distro, Linux path).
/// Understands `\\wsl.localhost\D\...`, `\\wsl$\D\...` and their `\\?\UNC\`
/// forms.
pub fn split_wsl_path(p: &Path) -> Option<(String, String)> {
    let s = p.to_string_lossy().replace('/', "\\");
    let lower = s.to_lowercase();
    let rest = ["\\\\?\\unc\\wsl.localhost\\", "\\\\?\\unc\\wsl$\\", "\\\\wsl.localhost\\", "\\\\wsl$\\"].iter().find_map(|pre| lower.starts_with(pre).then(|| &s[pre.len()..]))?;
    let (distro, path) = rest.split_once('\\').unwrap_or((rest, ""));
    if distro.is_empty() {
        return None;
    }
    Some((distro.to_owned(), format!("/{}", path.replace('\\', "/")).replace("//", "/")))
}

/// The sandbox route for a folder, if it is inside a routed distro.
pub fn route_for(cwd: &Path) -> Option<(String, String)> {
    let (d, p) = split_wsl_path(cwd)?;
    let routed = ROUTED.read().ok()?;
    routed.iter().find(|r| r.eq_ignore_ascii_case(&d)).map(|r| (r.clone(), p))
}

/// The Linux path of a sandbox folder (for matching paths in output).
pub fn linux_path(p: &Path) -> Option<String> {
    split_wsl_path(p).map(|(_, l)| l)
}

/// The Windows path of a file inside a distro.
pub fn host_path(distro: &str, linux: &str) -> PathBuf {
    PathBuf::from(format!("\\\\wsl.localhost\\{distro}{}", linux.replace('/', "\\")))
}

/// A job ID the launcher accepts (letters, digits, - and _).
pub fn job_id(call_id: &str) -> String {
    call_id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).take(80).collect()
}

/// The command that runs `command` in the sandbox: as root only up to the
/// launcher, which drops to `lu`. Extra environment goes as NAME=VALUE
/// arguments (WSL does not pass Windows variables in).
pub fn launch_command(distro: &str, job: &str, linux_cwd: &str, env: &[(String, String)], command: &str) -> Command {
    let mut c = wsl();
    c.args(["-d", distro, "-u", "root", "--cd", "/", "--exec", &format!("{LIB}/launch"), job, linux_cwd]);
    for (k, v) in env {
        c.arg(format!("{k}={v}"));
    }
    c.arg("--").arg(command);
    c
}

/// End every process of a job (timeout or cancel). Returns how many were
/// left (0 = gone).
pub fn kill_job(distro: &str, job: &str) -> R<u32> {
    let out = run_wsl(&["-d", distro, "-u", "root", "--cd", "/", "--exec", &format!("{LIB}/kill"), job], None, Duration::from_secs(20))?;
    Ok(out.lines().find_map(|l| l.strip_prefix("left ")).and_then(|n| n.trim().parse().ok()).unwrap_or(0))
}

/// End jobs left from before (Lu or the sandbox stopped mid-job). Returns
/// their job IDs, to be marked "ended uncertainly".
pub fn reconcile(distro: &str) -> R<Vec<String>> {
    let out = run_wsl(&["-d", distro, "-u", "root", "--cd", "/", "--exec", &format!("{LIB}/reconcile")], None, Duration::from_secs(60))?;
    Ok(out.lines().filter_map(|l| l.strip_prefix("ended ")).filter_map(|l| l.split_whitespace().next()).map(str::to_owned).collect())
}

// ---------------------------------------------------------------- calling wsl.exe

/// wsl.exe, quiet (no console window) and with UTF-8 output.
pub fn wsl() -> Command {
    let mut c = Command::new("wsl.exe");
    c.env("WSL_UTF8", "1");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c
}

/// Run wsl.exe with optional input and a time limit; the output on
/// success, the error text otherwise.
pub fn run_wsl(args: &[&str], input: Option<&[u8]>, limit: Duration) -> R<String> {
    let mut c = wsl();
    c.args(args).stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = c.spawn().map_err(|e| SandboxError::NoWsl(e.to_string()))?;
    if let (Some(data), Some(mut stdin)) = (input, child.stdin.take()) {
        let data = data.to_vec();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&data);
        });
    }
    let mut out = child.stdout.take().ok_or_else(|| SandboxError::Wsl("no output".into()))?;
    let mut err = child.stderr.take().ok_or_else(|| SandboxError::Wsl("no output".into()))?;
    let o = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = out.read_to_end(&mut b);
        b
    });
    let e = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = err.read_to_end(&mut b);
        b
    });
    let started = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if started.elapsed() > limit {
            let _ = child.kill();
            return Err(SandboxError::Wsl(format!("wsl {} took longer than {} s", args.join(" "), limit.as_secs())));
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let o = text(&o.join().unwrap_or_default());
    let e = text(&e.join().unwrap_or_default());
    if status.success() {
        Ok(o)
    } else {
        Err(SandboxError::Wsl(format!("{} {}", e.trim(), o.trim()).trim().to_owned()))
    }
}

/// wsl.exe's own messages are UTF-16 on some versions even with WSL_UTF8.
fn text(b: &[u8]) -> String {
    if b.len() >= 2 && b.iter().skip(1).step_by(2).take(20).all(|x| *x == 0) && b.iter().step_by(2).take(20).any(|x| *x != 0) {
        let u: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        return String::from_utf16_lossy(&u);
    }
    String::from_utf8_lossy(b).into_owned()
}

/// Whether WSL 2 is installed.
pub fn wsl_available() -> bool {
    cfg!(windows) && run_wsl(&["--status"], None, Duration::from_secs(30)).is_ok()
}

/// The distros installed (names only).
pub fn distros() -> R<Vec<String>> {
    Ok(run_wsl(&["-l", "-q"], None, Duration::from_secs(30))?.lines().map(|l| l.trim().trim_matches('\0').to_owned()).filter(|l| !l.is_empty()).collect())
}

pub fn exists(distro: &str) -> bool {
    distros().map(|d| d.iter().any(|x| x.eq_ignore_ascii_case(distro))).unwrap_or(false)
}

/// Run a shell script in the distro as a user, script on standard input.
pub fn script(distro: &str, user: &str, body: &str, limit: Duration) -> R<String> {
    let body = body.replace("\r\n", "\n");
    run_wsl(&["-d", distro, "-u", user, "--cd", "/", "--exec", "bash", "-s"], Some(body.as_bytes()), limit)
}

/// Stop only this distro (never `wsl --shutdown`).
pub fn terminate(distro: &str) -> R<()> {
    run_wsl(&["--terminate", distro], None, Duration::from_secs(60)).map(|_| ())
}

// ---------------------------------------------------------------- the image

/// The base image in `dir`, downloaded first if missing. Its SHA-256 is
/// checked against Canonical's published value before every use.
pub fn image(dir: &Path, download: bool, progress: &dyn Fn(u64, u64)) -> R<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let file = dir.join(IMAGE_FILE);
    if !file.exists() {
        if !download {
            return Err(SandboxError::Download(format!("{IMAGE_FILE} is not downloaded yet")));
        }
        let part = dir.join(format!("{IMAGE_FILE}.part"));
        let resp = ureq::get(IMAGE_URL).call().map_err(|e| SandboxError::Download(e.to_string()))?;
        let mut body = resp.into_body().into_reader();
        let mut out = std::fs::File::create(&part)?;
        let mut buf = vec![0u8; 1 << 20];
        let mut got = 0u64;
        loop {
            let n = body.read(&mut buf).map_err(|e| SandboxError::Download(e.to_string()))?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
            got += n as u64;
            progress(got, IMAGE_BYTES);
        }
        drop(out);
        std::fs::rename(&part, &file)?;
    }
    let mut h = Sha256::new();
    let mut f = std::fs::File::open(&file)?;
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    let got = format!("{:x}", h.finalize());
    if got != IMAGE_SHA256 {
        let _ = std::fs::remove_file(&file);
        return Err(SandboxError::Download(format!("{IMAGE_FILE} does not match Canonical's SHA-256 (got {got}); it was deleted")));
    }
    Ok(file)
}

// ---------------------------------------------------------------- create

/// The distro's own settings (IDE-03 section 4): no Windows drives, no
/// Windows programs, no Windows PATH, `lu` by default.
pub const WSL_CONF: &str = "# Lu sandbox (IDE-03): isolated from Windows. Changed only by Lu.\n[automount]\nenabled = false\nmountFsTab = false\n\n[interop]\nenabled = false\nappendWindowsPath = false\n\n[user]\ndefault = lu\n\n[boot]\nsystemd = false\n";

/// Lu's setup, as root: settings, the unprivileged user, the folders, the
/// scripts, and the base tools if any are missing.
fn setup_script() -> String {
    let lf = |s: &str| s.replace("\r\n", "\n");
    format!(
        r#"set -eu
export DEBIAN_FRONTEND=noninteractive
cat > /etc/wsl.conf <<'LU_EOF'
{conf}LU_EOF
# No first-run setup screen when Lu starts the distro.
if [ -f /etc/wsl-distribution.conf ]; then sed -i 's/^command *=.*oobe.*/# &/' /etc/wsl-distribution.conf || true; fi
id {user} >/dev/null 2>&1 || useradd -m -s /bin/bash -U {user}
for g in sudo admin wheel adm docker lxd; do gpasswd -d {user} "$g" >/dev/null 2>&1 || true; done
passwd -l {user} >/dev/null
rm -f /etc/sudoers.d/{user}
install -d -o {user} -g {user} -m 0755 /home/{user}/projects /home/{user}/inbox /home/{user}/outbox /home/{user}/.lu-ide /home/{user}/.lu-ide/jobs /home/{user}/.lu-ide/capture /home/{user}/.lu-ide/logs
install -d -o root -g root -m 0755 {lib}
cat > {lib}/launch <<'LU_EOF'
{launch}LU_EOF
cat > {lib}/kill <<'LU_EOF'
{kill}LU_EOF
cat > {lib}/reconcile <<'LU_EOF'
{reconcile}LU_EOF
chown root:root {lib}/launch {lib}/kill {lib}/reconcile
chmod 0755 {lib}/launch {lib}/kill {lib}/reconcile
need=""
for t in git curl xz unzip zip setpriv ps tar gzip; do command -v $t >/dev/null 2>&1 || need="$need $t"; done
[ -e /etc/ssl/certs/ca-certificates.crt ] || need="$need ca-certificates"
if [ -n "$need" ]; then
  apt-get update -qq
  apt-get install -y -qq --no-install-recommends git curl ca-certificates xz-utils unzip zip util-linux procps tar gzip
fi
echo LU_SETUP_OK
"#,
        conf = WSL_CONF,
        user = USER,
        lib = LIB,
        launch = lf(LAUNCH),
        kill = lf(KILL),
        reconcile = lf(RECONCILE),
    )
}

/// Create the distro from the image into `install_dir` and set it up. The
/// distro is restarted so its settings apply. Then run the self-test.
pub fn create(distro: &str, install_dir: &Path, image: &Path, progress: &dyn Fn(&str)) -> R<SelfTest> {
    if !wsl_available() {
        return Err(SandboxError::NoWsl("wsl.exe --status failed".into()));
    }
    if exists(distro) {
        return Err(SandboxError::Wsl(format!("{distro} already exists")));
    }
    std::fs::create_dir_all(install_dir)?;
    progress("Creating the sandbox from the Ubuntu image…");
    run_wsl(&["--import", distro, &install_dir.to_string_lossy(), &image.to_string_lossy(), "--version", "2"], None, Duration::from_secs(900))?;
    progress("Setting it up (isolation, the user lu, Lu's scripts, base tools)…");
    let out = script(distro, "root", &setup_script(), Duration::from_secs(1800));
    match out {
        Ok(o) if o.contains("LU_SETUP_OK") => {}
        Ok(o) => return Err(SandboxError::Wsl(format!("setup did not finish: {}", tail(&o)))),
        Err(e) => return Err(SandboxError::Wsl(format!("setup failed: {e}"))),
    }
    progress("Restarting it so the settings apply…");
    terminate(distro)?;
    progress("Checking it…");
    self_test(distro)
}

/// Re-apply settings, user, folders and scripts (repair step 2).
pub fn reapply(distro: &str) -> R<()> {
    let out = script(distro, "root", &setup_script(), Duration::from_secs(1800))?;
    if !out.contains("LU_SETUP_OK") {
        return Err(SandboxError::Wsl(format!("setup did not finish: {}", tail(&out))));
    }
    terminate(distro)
}

fn tail(s: &str) -> String {
    s.lines().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n")
}

/// Remove a distro and its files (user-confirmed delete, or a test distro).
pub fn unregister(distro: &str) -> R<()> {
    run_wsl(&["--unregister", distro], None, Duration::from_secs(300)).map(|_| ())
}

// ---------------------------------------------------------------- self-test

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub name: &'static str,
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SelfTest {
    pub checks: Vec<Check>,
    pub free_mib: Option<u64>,
}
impl SelfTest {
    /// The isolation checks passed: code may run in it.
    pub fn isolated(&self) -> bool {
        ["runs as lu", "no root for lu", "no Windows drives", "no Windows programs"].iter().all(|n| self.checks.iter().any(|c| c.name == *n && c.ok))
    }
    pub fn ok(&self) -> bool {
        self.checks.iter().all(|c| c.ok)
    }
}

/// The self-test (IDE-03 section 5.6).
pub fn self_test(distro: &str) -> R<SelfTest> {
    let body = r#"
echo "uid=$(id -u)"
if sudo -n true 2>/dev/null; then echo "sudo=yes"; else echo "sudo=no"; fi
if su -c true root </dev/null >/dev/null 2>&1; then echo "su=yes"; else echo "su=no"; fi
# Windows drives appear as single letters (/mnt/c); /mnt/wsl and /mnt/wslg
# are WSL's own folders.
for d in /mnt/?/; do [ -d "$d" ] && [ -n "$(ls -A "$d" 2>/dev/null)" ] && echo "mount=$d"; done
mount | grep -iE ' type (9p|drvfs|virtiofs) ' | grep -viE 'wslg|/mnt/wsl |/usr/lib/wsl' | awk '{print "mount=" $3}'
# The real test: Lu put a Windows program in reach; it must not start.
exe=/home/lu/.lu-ide/selftest-whoami.exe
if [ -f "$exe" ]; then
  chmod +x "$exe" 2>/dev/null
  if out=$("$exe" 2>&1) && [ -n "$out" ]; then echo "interop=ran"; else echo "interop=off"; fi
else
  echo "interop=untested"
fi
if command -v cmd.exe >/dev/null 2>&1 || command -v powershell.exe >/dev/null 2>&1; then echo "winpath=yes"; else echo "winpath=no"; fi
df -Pk /home/lu | tail -n1 | awk '{print "freekb=" $4}'
if grep -q " /sys/fs/cgroup cgroup2 " /proc/mounts; then echo "cgroup=v2"; else echo "cgroup=no"; fi
cat /home/lu/.lu-ide/selftest-win.txt 2>/dev/null | sed 's/^/fromwin=/'
echo "lu-test-from-linux" > /home/lu/.lu-ide/selftest-lin.txt && echo "wrote=yes"
"#;
    // Windows writes first, through the share.
    let share = host_path(distro, "/home/lu/.lu-ide/selftest-win.txt");
    let wrote_win = std::fs::write(&share, "lu-test-from-windows\n").is_ok();
    // A harmless Windows program, to prove Windows programs cannot start.
    let exe = host_path(distro, "/home/lu/.lu-ide/selftest-whoami.exe");
    let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let _ = std::fs::copy(Path::new(&windir).join("System32").join("whoami.exe"), &exe);
    let out = script(distro, USER, body, Duration::from_secs(120));
    let _ = std::fs::remove_file(&exe);
    let out = out?;
    let get = |k: &str| out.lines().find_map(|l| l.strip_prefix(&format!("{k}="))).map(str::trim).map(str::to_owned);
    let uid = get("uid").unwrap_or_default();
    let mounts: Vec<String> = out.lines().filter_map(|l| l.strip_prefix("mount=")).map(str::to_owned).collect();
    let free_mib = get("freekb").and_then(|k| k.parse::<u64>().ok()).map(|k| k / 1024);
    let back = std::fs::read_to_string(host_path(distro, "/home/lu/.lu-ide/selftest-lin.txt")).unwrap_or_default();
    let checks = vec![
        Check { name: "runs as lu", ok: !uid.is_empty(), detail: format!("user id {uid}") },
        Check { name: "no root for lu", ok: uid != "0" && get("sudo").as_deref() == Some("no") && get("su").as_deref() == Some("no"), detail: format!("uid {uid}, sudo {}, su {}", get("sudo").unwrap_or_default(), get("su").unwrap_or_default()) },
        Check { name: "no Windows drives", ok: mounts.is_empty(), detail: if mounts.is_empty() { "nothing under /mnt".into() } else { format!("visible: {}", mounts.join(", ")) } },
        Check { name: "no Windows programs", ok: get("interop").as_deref() == Some("off") && get("winpath").as_deref() == Some("no"), detail: format!("interop {}, Windows PATH {}", get("interop").unwrap_or_default(), get("winpath").unwrap_or_default()) },
        Check { name: "disk space", ok: free_mib.is_some_and(|m| m >= MIN_FREE_MIB), detail: free_mib.map(|m| format!("{} GB free", m / 1024)).unwrap_or_else(|| "unknown".into()) },
        Check { name: "process groups", ok: get("cgroup").as_deref() == Some("v2"), detail: format!("cgroup {}", get("cgroup").unwrap_or_default()) },
        Check { name: "files both ways", ok: wrote_win && get("fromwin").as_deref() == Some("lu-test-from-windows") && back.trim() == "lu-test-from-linux", detail: "Windows to sandbox and back through the share".into() },
    ];
    Ok(SelfTest { checks, free_mib })
}

// ---------------------------------------------------------------- tools

/// One installed tool, for the model's environment facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tool {
    pub name: String,
    pub version: String,
    pub path: String,
}

/// Every compiler and package manager in the sandbox, with version and
/// path, including tools the model installed in its own home folder
/// (owner answer IDE-04 Q1).
pub fn registry(distro: &str) -> R<Vec<Tool>> {
    let body = r#"
for t in python3 pip3 uv pytest poetry pipenv cargo rustc rustup gcc g++ clang cmake ninja make meson gdb lldb java javac mvn gradle node npm pnpm yarn bun go dotnet git; do
  p=$(command -v "$t" 2>/dev/null) || continue
  v=$("$t" --version 2>&1 | head -n1 | tr -d '\r')
  [ -z "$v" ] && v=$("$t" -version 2>&1 | head -n1 | tr -d '\r')
  echo "$t|$v|$p"
done
for d in /home/lu/.local/bin /home/lu/.cargo/bin; do
  [ -d "$d" ] || continue
  for f in "$d"/*; do [ -x "$f" ] && echo "home|$(basename "$f")|$f"; done
done
"#;
    let out = script(distro, USER, body, Duration::from_secs(120))?;
    let mut tools: Vec<Tool> = Vec::new();
    for l in out.lines() {
        let parts: Vec<&str> = l.splitn(3, '|').collect();
        if parts.len() != 3 {
            continue;
        }
        if parts[0] == "home" {
            if !tools.iter().any(|t| t.name == parts[1]) {
                tools.push(Tool { name: parts[1].into(), version: String::new(), path: parts[2].into() });
            }
        } else {
            tools.push(Tool { name: parts[0].into(), version: parts[1].chars().take(80).collect(), path: parts[2].into() });
        }
    }
    Ok(tools)
}

/// The short line the model gets about the sandbox's tools.
pub fn registry_line(tools: &[Tool]) -> String {
    if tools.is_empty() {
        return String::new();
    }
    let list: Vec<String> = tools.iter().filter(|t| !t.version.is_empty()).map(|t| format!("{} ({}, {})", t.name, t.version, t.path)).collect();
    let home: Vec<&str> = tools.iter().filter(|t| t.version.is_empty()).map(|t| t.name.as_str()).collect();
    format!(
        "[Lu sandbox tools: installed in the sandbox, no need to search for them] {}{}",
        list.join("; "),
        if home.is_empty() { String::new() } else { format!(". Also in your home folder: {}", home.join(", ")) }
    )
}

/// Toolchains Lu installs on demand (IDE-03 5.2, IDE-04 section 8, owner
/// answers): from the Ubuntu archive as root; uv and Rust from their
/// official installers into lu's home, as lu.
pub fn toolchain_steps(language: &str) -> Option<Vec<(&'static str, &'static str)>> {
    Some(match language {
        "Python" => vec![
            ("root", "apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends python3 python3-venv python3-pip python3-pytest"),
            ("lu", "command -v uv >/dev/null || (curl -LsSf https://astral.sh/uv/install.sh | sh)"),
        ],
        "Rust" => vec![
            ("root", "apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends build-essential pkg-config"),
            ("lu", "command -v cargo >/dev/null || [ -x ~/.cargo/bin/cargo ] || (curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal)"),
        ],
        "C and C++" => vec![("root", "apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends build-essential cmake ninja-build make meson gdb pkg-config")],
        // Ubuntu's OpenJDK first (owner answer IDE-04 Q3); Gradle by the
        // project's wrapper.
        "Java" => vec![("root", "apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends default-jdk-headless maven")],
        "JavaScript and TypeScript" => vec![("root", "apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends nodejs npm")],
        _ => return None,
    })
}

/// Install a language's toolchain. Returns the output, the real error text
/// on failure.
pub fn install_toolchain(distro: &str, language: &str) -> R<String> {
    let steps = toolchain_steps(language).ok_or_else(|| SandboxError::Wsl(format!("Lu has no toolchain recipe for {language} yet")))?;
    let mut all = String::new();
    for (user, cmd) in steps {
        let out = script(distro, user, &format!("set -e\ncd ~ 2>/dev/null || cd /\n{cmd}\n"), Duration::from_secs(3600))?;
        all.push_str(&out);
    }
    Ok(all)
}

// ---------------------------------------------------------------- backups and copies

/// Export the whole distro (projects and all) to a file (IDE-03 5.7).
pub fn backup(distro: &str, dir: &Path, keep: usize) -> R<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let stamp = chrono_stamp();
    let file = dir.join(format!("{distro}-{stamp}.tar"));
    run_wsl(&["--export", distro, &file.to_string_lossy()], None, Duration::from_secs(3600))?;
    prune(dir, &format!("{distro}-"), ".tar", keep);
    Ok(file)
}

/// A lightweight copy of the projects to the Windows side (owner answer
/// IDE-03 Q3): one compressed archive, generated folders left out.
pub fn copy_projects(distro: &str, dir: &Path, keep: usize, exclude: &[String]) -> R<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let file = dir.join(format!("projects-{}.tar.gz", chrono_stamp()));
    let mut c = wsl();
    c.args(["-d", distro, "-u", USER, "--cd", "/home/lu", "--exec", "tar", "-czf", "-"]);
    for e in exclude {
        c.arg(format!("--exclude={e}"));
    }
    c.arg("projects").stdout(Stdio::piped()).stderr(Stdio::null()).stdin(Stdio::null());
    let mut child = c.spawn().map_err(|e| SandboxError::NoWsl(e.to_string()))?;
    let mut out = child.stdout.take().ok_or_else(|| SandboxError::Wsl("no output".into()))?;
    let mut f = std::fs::File::create(&file)?;
    std::io::copy(&mut out, &mut f)?;
    let status = child.wait()?;
    if !status.success() && status.code() != Some(1) {
        let _ = std::fs::remove_file(&file);
        return Err(SandboxError::Wsl("the project copy failed".into()));
    }
    prune(dir, "projects-", ".tar.gz", keep);
    Ok(file)
}

fn prune(dir: &Path, prefix: &str, suffix: &str, keep: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.file_name().is_some_and(|n| { let n = n.to_string_lossy(); n.starts_with(prefix) && n.ends_with(suffix) })).collect();
    files.sort();
    if files.len() > keep {
        for f in &files[..files.len() - keep] {
            let _ = std::fs::remove_file(f);
        }
    }
}

fn chrono_stamp() -> String {
    let s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    format!("{s}")
}

// ---------------------------------------------------------------- state

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    NoWsl,
    Missing,
    Ready,
    Degraded,
    Broken,
    /// The isolation check failed: nothing runs in it.
    Unsafe,
}
impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoWsl => "no-wsl",
            Self::Missing => "missing",
            Self::Ready => "ready",
            Self::Degraded => "degraded",
            Self::Broken => "broken",
            Self::Unsafe => "unsafe",
        }
    }
}

/// The state from a self-test.
pub fn state_of(t: &SelfTest) -> State {
    if !t.isolated() {
        State::Unsafe
    } else if t.ok() {
        State::Ready
    } else {
        State::Degraded
    }
}

/// A saved self-test: state, free MiB, and the checks as (name, ok, detail).
pub type LastTest = (String, Option<u64>, Vec<(String, bool, String)>);

/// What Lu remembers about the sandbox: the last self-test and the tool
/// registry (the manifest, kept in SQLite on the Windows side).
pub struct SandboxStore {
    conn: Mutex<Connection>,
}
impl SandboxStore {
    pub fn open(path: &Path) -> R<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS sandbox_state(
               distro TEXT PRIMARY KEY,
               state TEXT NOT NULL,
               free_mib INTEGER,
               checks TEXT NOT NULL,
               image_sha256 TEXT,
               at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
             );
             CREATE TABLE IF NOT EXISTS sandbox_tools(
               distro TEXT NOT NULL,
               name TEXT NOT NULL,
               version TEXT NOT NULL,
               path TEXT NOT NULL,
               PRIMARY KEY(distro, name)
             );",
        )?;
        Ok(Self { conn: Mutex::new(conn) })
    }
    pub fn save_test(&self, distro: &str, t: &SelfTest) -> R<()> {
        let checks = t.checks.iter().map(|c| format!("{}\u{1f}{}\u{1f}{}", c.name, c.ok as u8, c.detail)).collect::<Vec<_>>().join("\u{1e}");
        let conn = self.conn.lock().map_err(|_| SandboxError::Db("locked".into()))?;
        conn.execute(
            "INSERT INTO sandbox_state(distro,state,free_mib,checks,image_sha256) VALUES(?1,?2,?3,?4,?5)
             ON CONFLICT(distro) DO UPDATE SET state=excluded.state, free_mib=excluded.free_mib, checks=excluded.checks, image_sha256=excluded.image_sha256, at=excluded.at",
            params![distro, state_of(t).as_str(), t.free_mib.map(|m| m as i64), checks, IMAGE_SHA256],
        )?;
        Ok(())
    }
    /// The last self-test: state, free space, checks (name, ok, detail).
    pub fn last_test(&self, distro: &str) -> R<Option<LastTest>> {
        let conn = self.conn.lock().map_err(|_| SandboxError::Db("locked".into()))?;
        let row: Option<(String, Option<i64>, String)> = conn.query_row("SELECT state,free_mib,checks FROM sandbox_state WHERE distro=?1", params![distro], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
        Ok(row.map(|(s, f, c)| {
            let checks = c.split('\u{1e}').filter(|x| !x.is_empty()).filter_map(|x| {
                let p: Vec<&str> = x.split('\u{1f}').collect();
                (p.len() == 3).then(|| (p[0].to_owned(), p[1] == "1", p[2].to_owned()))
            }).collect();
            (s, f.map(|x| x as u64), checks)
        }))
    }
    pub fn forget(&self, distro: &str) -> R<()> {
        let conn = self.conn.lock().map_err(|_| SandboxError::Db("locked".into()))?;
        conn.execute("DELETE FROM sandbox_state WHERE distro=?1", params![distro])?;
        conn.execute("DELETE FROM sandbox_tools WHERE distro=?1", params![distro])?;
        Ok(())
    }
    pub fn save_tools(&self, distro: &str, tools: &[Tool]) -> R<()> {
        let mut conn = self.conn.lock().map_err(|_| SandboxError::Db("locked".into()))?;
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM sandbox_tools WHERE distro=?1", params![distro])?;
        for t in tools {
            tx.execute("INSERT OR REPLACE INTO sandbox_tools(distro,name,version,path) VALUES(?1,?2,?3,?4)", params![distro, t.name, t.version, t.path])?;
        }
        tx.commit()?;
        Ok(())
    }
    pub fn tools(&self, distro: &str) -> R<Vec<Tool>> {
        let conn = self.conn.lock().map_err(|_| SandboxError::Db("locked".into()))?;
        let mut stmt = conn.prepare("SELECT name,version,path FROM sandbox_tools WHERE distro=?1 ORDER BY name")?;
        let rows = stmt.query_map(params![distro], |r| Ok(Tool { name: r.get(0)?, version: r.get(1)?, path: r.get(2)? }))?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}
