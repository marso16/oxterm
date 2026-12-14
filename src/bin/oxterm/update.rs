//! Checking for and installing new releases from GitHub (Windows only).
//!
//! Nothing is bundled for this, so the exe doesn't grow: the work is done by
//! tools every Windows 10 and 11 PC has, called by their full path in
//! System32 so a program of the same name elsewhere can't stand in:
//!
//! - `curl.exe` finds the latest release by following GitHub's
//!   `/releases/latest` redirect to `/releases/tag/v<version>`, then
//!   downloads the installer and `SHA256SUMS.txt` next to it.
//! - `certutil.exe` computes the installer's SHA-256, which must match.
//! - `msiexec.exe` installs it. The installer replaces the installed version
//!   in place (see `MajorUpgrade` in `packaging/oxterm.wxs`), keeping
//!   sessions and settings, which live in `%APPDATA%`.
//!
//! The check runs once at start (unless turned off in the settings) and
//! when the user clicks "Check now". Copies that weren't installed with the
//! MSI (the portable zip) are pointed to the release page instead.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;

use eframe::egui::{self, RichText};

use crate::theme;

/// This build's version, e.g. "0.1.0".
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");
/// "https://github.com/<owner>/<repo>", from Cargo.toml.
const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");

/// A release newer than this build.
#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    /// The git tag, e.g. "v0.2.0".
    pub tag: String,
    /// The version from the tag, e.g. "0.2.0".
    pub version: String,
}

impl Release {
    pub fn page_url(&self) -> String {
        format!("{REPOSITORY}/releases/tag/{}", self.tag)
    }

    fn file_url(&self, name: &str) -> String {
        format!("{REPOSITORY}/releases/download/{}/{name}", self.tag)
    }

    /// Named as `packaging/build-msi.sh` names it.
    fn msi_name(&self) -> String {
        format!("oxterm-{}-x64.msi", self.version)
    }
}

enum State {
    Idle,
    Checking {
        /// Started by "Check now", so the outcome is worth a message even
        /// when there's nothing new.
        manual: bool,
    },
    UpToDate,
    Available(Release),
    Downloading {
        release: Release,
        /// Where curl is writing, to show progress by its size.
        part: PathBuf,
        /// Expected size in bytes, if the server said.
        size: Option<u64>,
    },
    Ready(Release, PathBuf),
    /// The check failed. `manual` as for `Checking`: a failed automatic
    /// check (e.g. offline) is only mentioned in the settings.
    CheckFailed {
        error: String,
        manual: bool,
    },
    DownloadFailed(Release, String),
}

enum Done {
    Checked(Result<Option<Release>, String>),
    Downloaded(Release, Result<PathBuf, String>),
}

pub struct Updater {
    state: State,
    results: Option<mpsc::Receiver<Done>>,
    /// The download's expected size, once the worker has looked it up.
    size_updates: Option<mpsc::Receiver<u64>>,
    ctx: egui::Context,
    /// "Later" was clicked: hide the banner until the next start.
    dismissed: bool,
    /// The user asked to install this; the app closes and runs it.
    install: Option<PathBuf>,
}

impl Updater {
    pub fn new(ctx: egui::Context, check_now: bool) -> Self {
        let mut updater = Self {
            state: State::Idle,
            results: None,
            size_updates: None,
            ctx,
            dismissed: false,
            install: None,
        };
        if check_now && supported() {
            updater.check(false);
        }
        updater
    }

    /// Run `job` on a worker thread; its result arrives in `poll`.
    fn spawn(&mut self, job: impl FnOnce() -> Done + Send + 'static) {
        let (tx, rx) = mpsc::channel();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(job());
            ctx.request_repaint();
        });
        self.results = Some(rx);
    }

    fn busy(&self) -> bool {
        matches!(
            self.state,
            State::Checking { .. } | State::Downloading { .. }
        )
    }

    pub fn check(&mut self, manual: bool) {
        if self.busy() {
            return;
        }
        self.state = State::Checking { manual };
        self.dismissed = false;
        self.spawn(|| Done::Checked(latest_release()));
    }

    fn download(&mut self, release: Release) {
        if self.busy() {
            return;
        }
        let dir = std::env::temp_dir().join("Oxterm update");
        let part = dir.join(format!("{}.part", release.msi_name()));
        self.state = State::Downloading {
            release: release.clone(),
            part: part.clone(),
            size: None,
        };
        // The size is looked up on the worker; until then progress is shown
        // without a percentage.
        let (size_tx, size_rx) = mpsc::channel();
        self.size_updates = Some(size_rx);
        self.spawn(move || {
            let result = download(&release, &dir, &part, &size_tx);
            Done::Downloaded(release, result)
        });
    }

    /// Pick up finished work. Call once per frame.
    pub fn poll(&mut self) {
        if let (State::Downloading { size, .. }, Some(rx)) = (&mut self.state, &self.size_updates)
            && let Ok(bytes) = rx.try_recv()
        {
            *size = Some(bytes);
        }
        let Some(done) = self.results.as_ref().and_then(|rx| rx.try_recv().ok()) else {
            return;
        };
        self.results = None;
        self.size_updates = None;
        let manual = matches!(self.state, State::Checking { manual: true });
        self.state = match done {
            Done::Checked(Ok(Some(release))) => State::Available(release),
            Done::Checked(Ok(None)) => State::UpToDate,
            Done::Checked(Err(error)) => State::CheckFailed { error, manual },
            Done::Downloaded(release, Ok(msi)) => State::Ready(release, msi),
            Done::Downloaded(release, Err(e)) => State::DownloadFailed(release, e),
        };
    }

    /// The installer the user wants to run now, if any.
    pub fn take_install(&mut self) -> Option<PathBuf> {
        self.install.take()
    }

    /// Back to "ready" after installing failed to start.
    pub fn install_failed(&mut self, error: String) {
        if let State::Ready(release, _) = &self.state {
            self.state = State::DownloadFailed(release.clone(), error);
        }
    }

    /// The banner at the top of the session manager, when there's news.
    pub fn banner(&mut self, ui: &mut egui::Ui) {
        if self.dismissed {
            return;
        }
        let mut action = None;
        let frame = egui::Frame::new()
            .fill(theme::ACCENT_SOFT)
            .stroke(egui::Stroke::new(1.0, theme::ACCENT.gamma_multiply(0.45)))
            .corner_radius(egui::CornerRadius::same(theme::RADIUS))
            .inner_margin(egui::Margin::symmetric(14, 10));
        let shown = match &self.state {
            State::Available(release) => {
                frame.show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    heading(ui, &format!("Oxterm {} is available", release.version));
                    dim(ui, &format!("You have version {CURRENT}."));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if installed() {
                            if ui.add(theme::primary_button("Update")).clicked() {
                                action = Some(Action::Download(release.clone()));
                            }
                        } else if ui
                            .add(theme::primary_button("Download"))
                            .on_hover_text("This copy wasn't installed with the installer, so get the new version from the release page.")
                            .clicked()
                        {
                            action = Some(Action::Open(release.page_url()));
                        }
                        if ui.add(theme::secondary_button("What's new")).clicked() {
                            action = Some(Action::Open(release.page_url()));
                        }
                        if ui.add(theme::ghost_button("Later")).clicked() {
                            action = Some(Action::Dismiss);
                        }
                    });
                });
                true
            }
            State::Downloading {
                release,
                part,
                size,
            } => {
                let done = std::fs::metadata(part).map(|m| m.len()).unwrap_or(0);
                frame.show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    heading(ui, &format!("Downloading Oxterm {}…", release.version));
                    ui.add_space(6.0);
                    let bar = match size {
                        Some(total) if *total > 0 => {
                            let fraction = (done as f32 / *total as f32).min(1.0);
                            egui::ProgressBar::new(fraction).show_percentage()
                        }
                        _ => egui::ProgressBar::new(0.0).animate(true),
                    };
                    ui.add(bar.fill(theme::ACCENT).desired_height(8.0));
                    dim(ui, &format!("{:.1} MB", done as f64 / 1_000_000.0));
                });
                self.ctx
                    .request_repaint_after(std::time::Duration::from_millis(250));
                true
            }
            State::Ready(release, msi) => {
                frame.show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    heading(
                        ui,
                        &format!("Oxterm {} is ready to install", release.version),
                    );
                    dim(
                        ui,
                        "Oxterm closes, updates and opens again. Your sessions and settings are kept.",
                    );
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.add(theme::primary_button("Restart and update")).clicked() {
                            action = Some(Action::Install(msi.clone()));
                        }
                        if ui.add(theme::ghost_button("Later")).clicked() {
                            action = Some(Action::Dismiss);
                        }
                    });
                });
                true
            }
            State::DownloadFailed(release, error) => {
                theme::notice(ui, true, &format!("Updating failed: {error}"));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.add(theme::secondary_button("Try again")).clicked() {
                        action = Some(Action::Download(release.clone()));
                    }
                    if ui
                        .add(theme::ghost_button("Open the release page"))
                        .clicked()
                    {
                        action = Some(Action::Open(release.page_url()));
                    }
                    if ui.add(theme::ghost_button("Later")).clicked() {
                        action = Some(Action::Dismiss);
                    }
                });
                true
            }
            State::CheckFailed {
                error,
                manual: true,
            } => {
                theme::notice(ui, true, &format!("Could not check for updates: {error}"));
                true
            }
            _ => false,
        };
        if shown {
            ui.add_space(12.0);
        }
        self.act(ui, action);
    }

    /// The "Updates" row in the settings. Returns `true` when the
    /// automatic-check setting changed.
    pub fn settings_row(&mut self, ui: &mut egui::Ui, check_on_start: &mut bool) -> bool {
        let mut changed = false;
        let mut action = None;
        ui.vertical(|ui| {
            changed = ui
                .checkbox(check_on_start, "Check for updates when Oxterm starts")
                .on_hover_text(
                    "Asks GitHub for the latest release. Nothing is installed without asking.",
                )
                .changed();
            ui.horizontal(|ui| {
                let button = ui.add_enabled(!self.busy(), theme::secondary_button("Check now"));
                if button.clicked() {
                    action = Some(Action::Check);
                }
                let (text, color) = match &self.state {
                    State::Idle => (format!("Version {CURRENT}"), theme::TEXT_DIM),
                    State::Checking { .. } => ("Checking…".to_string(), theme::TEXT_DIM),
                    State::UpToDate => (
                        format!("You have the latest version ({CURRENT})."),
                        theme::GREEN,
                    ),
                    State::Available(r)
                    | State::Downloading { release: r, .. }
                    | State::Ready(r, _)
                    | State::DownloadFailed(r, _) => {
                        (format!("Oxterm {} is available.", r.version), theme::ACCENT)
                    }
                    State::CheckFailed { error, .. } => (error.clone(), theme::RED),
                };
                ui.add(egui::Label::new(RichText::new(text).color(color)).truncate());
            });
        });
        self.act(ui, action);
        changed
    }

    fn act(&mut self, ui: &egui::Ui, action: Option<Action>) {
        match action {
            None => {}
            Some(Action::Check) => self.check(true),
            Some(Action::Download(release)) => self.download(release),
            Some(Action::Open(url)) => ui.ctx().open_url(egui::OpenUrl::new_tab(url)),
            Some(Action::Install(msi)) => self.install = Some(msi),
            Some(Action::Dismiss) => self.dismissed = true,
        }
    }
}

enum Action {
    Check,
    Download(Release),
    Open(String),
    Install(PathBuf),
    Dismiss,
}

fn heading(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).strong().color(theme::TEXT_STRONG));
}

fn dim(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(12.0).color(theme::TEXT_DIM));
}

// ------------------------------------------------------------ the real work

/// Updating works only on Windows: the installer is an MSI.
pub fn supported() -> bool {
    cfg!(windows)
}

/// Whether this copy was installed by the MSI, which puts it in
/// `%LOCALAPPDATA%\Programs\Oxterm`. Only those can be updated in place.
pub fn installed() -> bool {
    let (Ok(exe), Some(local)) = (std::env::current_exe(), std::env::var_os("LOCALAPPDATA")) else {
        return false;
    };
    let expected = Path::new(&local).join("Programs").join("Oxterm");
    exe.parent().is_some_and(|dir| same_path(dir, &expected))
}

/// Windows paths compare case-insensitively.
fn same_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        p.to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_lowercase()
    };
    norm(a) == norm(b)
}

/// Ask GitHub for the latest release. `None` when it isn't newer than this
/// build, or when there's no release yet.
fn latest_release() -> Result<Option<Release>, String> {
    // GitHub answers /releases/latest with a redirect to the release's
    // page; curl follows it and prints where it ended up.
    let url = format!("{REPOSITORY}/releases/latest");
    let mut curl = tool("curl.exe");
    curl.args([
        "-fsSL",
        "--max-time",
        "30",
        "-o",
        "NUL",
        "-w",
        "%{url_effective}",
    ])
    .arg(&url);
    let final_url = run(curl).map_err(|e| {
        // GitHub answers 404 when the repository is private (the updater
        // isn't signed in) or has no published release.
        if e.contains("error: 404") {
            format!(
                "GitHub has no public release at {REPOSITORY}/releases \
                 (the repository may be private)"
            )
        } else {
            format!("could not reach GitHub ({e})")
        }
    })?;
    Ok(release_from_url(&final_url).filter(|r| is_newer(&r.version, CURRENT)))
}

/// `https://github.com/o/r/releases/tag/v0.2.0` -> v0.2.0. Anything else
/// (e.g. the releases list, when there's no release yet) gives `None`.
fn release_from_url(url: &str) -> Option<Release> {
    let tag = url.trim().rsplit_once("/releases/tag/")?.1;
    let tag = tag.split(['?', '#']).next()?.trim_end_matches('/');
    let version = tag.strip_prefix('v').unwrap_or(tag);
    parse_version(version)?;
    Some(Release {
        tag: tag.to_string(),
        version: version.to_string(),
    })
}

/// `1.2.3` (optionally with a `-beta` / `+build` suffix, ignored) as numbers.
fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let core = text.trim().split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
    let major = parts.next()??;
    let minor = parts.next().unwrap_or(Some(0))?;
    let patch = parts.next().unwrap_or(Some(0))?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn is_newer(candidate: &str, current: &str) -> bool {
    match (parse_version(candidate), parse_version(current)) {
        (Some(c), Some(cur)) => c > cur,
        _ => false,
    }
}

/// Download the release's installer into `dir` and check its SHA-256
/// against the release's `SHA256SUMS.txt`. Sends the expected size on
/// `size` as soon as it's known.
fn download(
    release: &Release,
    dir: &Path,
    part: &Path,
    size: &mpsc::Sender<u64>,
) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    let name = release.msi_name();
    let url = release.file_url(&name);

    let mut curl = tool("curl.exe");
    curl.args(["-fsSL", "--max-time", "60"])
        .arg(release.file_url("SHA256SUMS.txt"));
    let sums = run(curl).map_err(|e| format!("could not get the checksums ({e})"))?;
    let expected = checksum_for(&sums, &name)
        .ok_or_else(|| format!("the release has no checksum for {name}"))?;

    // The size, for the progress bar: the last Content-Length after
    // following the redirects to GitHub's file storage.
    let mut head = tool("curl.exe");
    head.args(["-fsSIL", "--max-time", "30"]).arg(&url);
    if let Some(bytes) = run(head).ok().as_deref().and_then(content_length) {
        let _ = size.send(bytes);
    }

    let _ = std::fs::remove_file(part);
    let mut curl = tool("curl.exe");
    // Give up if the download stalls (under 1 KB/s for a minute).
    curl.args([
        "-fsSL",
        "--retry",
        "2",
        "--speed-limit",
        "1024",
        "--speed-time",
        "60",
        "-o",
    ])
    .arg(part)
    .arg(&url);
    run(curl).map_err(|e| format!("the download failed ({e})"))?;

    let actual = sha256(part)?;
    if actual != expected {
        let _ = std::fs::remove_file(part);
        return Err("the download was damaged (its checksum doesn't match). Try again.".into());
    }
    let msi = dir.join(&name);
    let _ = std::fs::remove_file(&msi);
    std::fs::rename(part, &msi).map_err(|e| format!("could not save the installer: {e}"))?;
    Ok(msi)
}

/// Find `name`'s hash in `sha256sum` output: `<hash>  <name>` per line.
fn checksum_for(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, file) = line.trim().split_once(char::is_whitespace)?;
        let file = file.trim().trim_start_matches('*');
        (file == name && is_sha256(hash)).then(|| hash.to_ascii_lowercase())
    })
}

/// The last `Content-Length` in curl's `-I -L` output (one header block per
/// redirect).
fn content_length(headers: &str) -> Option<u64> {
    headers
        .lines()
        .filter_map(|l| l.split_once(':'))
        .filter(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
        .filter_map(|(_, v)| v.trim().parse().ok())
        .next_back()
}

fn is_sha256(text: &str) -> bool {
    text.len() == 64 && text.chars().all(|c| c.is_ascii_hexdigit())
}

/// SHA-256 of a file with `certutil -hashfile`. Its other lines are in the
/// system's language, so look for the line that is a hash. (Older Windows
/// versions put spaces between the bytes.)
fn sha256(path: &Path) -> Result<String, String> {
    let mut certutil = tool("certutil.exe");
    certutil.arg("-hashfile").arg(path).arg("SHA256");
    let out = run(certutil).map_err(|e| format!("could not check the download ({e})"))?;
    out.lines()
        .map(|l| l.replace(' ', ""))
        .find(|l| is_sha256(l))
        .map(|l| l.to_ascii_lowercase())
        .ok_or_else(|| "could not check the download (no hash from certutil)".into())
}

/// Run the installer after Oxterm has closed, then start Oxterm again.
/// `cmd` waits two seconds (with `ping`, which works without a console
/// window) so this process has exited and its files can be replaced.
#[cfg(windows)]
pub fn launch_installer(msi: &Path) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    let exe = std::env::current_exe()?;
    let sys = system32();
    let quoted = |p: &Path| format!("\"{}\"", p.display());
    // With /S, cmd removes exactly the outer pair of quotes and runs the
    // rest as written, so each path keeps its own quotes.
    let script = format!(
        "/S /C \"{ping} -n 3 127.0.0.1 >NUL & {msiexec} /i {msi} /passive /norestart && start \"\" {exe}\"",
        ping = quoted(&sys.join("PING.EXE")),
        msiexec = quoted(&sys.join("msiexec.exe")),
        msi = quoted(msi),
        exe = quoted(&exe),
    );
    Command::new(sys.join("cmd.exe"))
        .raw_arg(script)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    Ok(())
}

#[cfg(not(windows))]
pub fn launch_installer(_msi: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Don't flash a console window for each tool.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn system32() -> PathBuf {
    let root = std::env::var_os("SystemRoot")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| r"C:\Windows".into());
    Path::new(&root).join("System32")
}

/// A Windows tool from System32, without a console window.
fn tool(name: &str) -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(system32().join(name));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// Run to completion; the output on success, the error output otherwise.
fn run(mut command: Command) -> Result<String, String> {
    let out = command.output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() {
            format!("exit status {}", out.status)
        } else {
            err
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_by_number() {
        assert!(is_newer("0.2.0", "0.1.0"));
        assert!(is_newer("0.10.0", "0.9.9"));
        assert!(is_newer("1.0", "0.9.9"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("0.1.0", "0.2.0"));
        // A suffix is ignored rather than treated as newer.
        assert!(!is_newer("0.1.0-beta", "0.1.0"));
        assert!(!is_newer("nonsense", "0.1.0"));
        assert_eq!(parse_version("1.2.3.4"), None);
    }

    #[test]
    fn release_is_read_from_the_redirect() {
        let r = release_from_url("https://github.com/o/r/releases/tag/v0.2.0\n").unwrap();
        assert_eq!((r.tag.as_str(), r.version.as_str()), ("v0.2.0", "0.2.0"));
        assert_eq!(r.msi_name(), "oxterm-0.2.0-x64.msi");
        assert!(r.file_url("x").ends_with("/releases/download/v0.2.0/x"));
        // No release yet: GitHub shows the (empty) releases list.
        assert_eq!(release_from_url("https://github.com/o/r/releases"), None);
        assert_eq!(
            release_from_url("https://github.com/o/r/releases/tag/latest"),
            None
        );
    }

    #[test]
    fn checksum_and_size_are_found() {
        let hash = "ab".repeat(32);
        let sums = format!(
            "{}  oxterm-0.2.0-windows-x64.zip\n{hash}  oxterm-0.2.0-x64.msi\n",
            "cd".repeat(32)
        );
        assert_eq!(checksum_for(&sums, "oxterm-0.2.0-x64.msi"), Some(hash));
        assert_eq!(checksum_for(&sums, "other.msi"), None);

        let headers = "HTTP/2 302\r\nlocation: x\r\ncontent-length: 0\r\n\r\n\
                       HTTP/2 200\r\nContent-Length: 18399232\r\n\r\n";
        assert_eq!(content_length(headers), Some(18_399_232));
    }

    #[test]
    fn install_folder_matches_case_insensitively() {
        assert!(same_path(
            Path::new(r"C:\Users\Me\AppData\Local\Programs\Oxterm"),
            Path::new(r"c:\users\me\appdata\local\programs\oxterm\"),
        ));
        assert!(!same_path(
            Path::new(r"C:\Tools"),
            Path::new(r"C:\Tools\Oxterm")
        ));
    }
}
