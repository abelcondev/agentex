//! Updates from the project's GitHub releases: the app asks for the latest
//! release, downloads its `.zip` for this Mac, checks the bundle inside, and
//! on restart a small shell script swaps it for the running `agentex.app`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use gpui_kit::{App, Context, Task};
use serde::Deserialize;

use crate::launch;

/// Where releases are published.
pub const REPO: &str = "abelcondev/agentex";
/// Overrides the latest-release URL (for testing against a local server).
const FEED_ENV: &str = "AGENTEX_UPDATE_FEED";
/// The bundle identifier a downloaded app must have.
const BUNDLE_ID: &str = "dev.agentex.app";
/// How often a running app looks again, when checking automatically.
const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

/// A `major.minor.patch` version; anything after `-` or `+` is ignored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(u64, u64, u64);

impl Version {
    /// Parses `1.2.3` or `v1.2.3`; a missing minor or patch counts as 0.
    pub fn parse(text: &str) -> Option<Self> {
        let core = text.trim().trim_start_matches('v');
        let core = core.split(['-', '+']).next()?;
        let mut parts = core.split('.').map(|n| n.parse::<u64>().ok());
        let major = parts.next()??;
        let minor = parts.next().unwrap_or(Some(0))?;
        let patch = parts.next().unwrap_or(Some(0))?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self(major, minor, patch))
    }

    /// This build's version.
    pub fn current() -> Self {
        Self::parse(env!("CARGO_PKG_VERSION")).expect("the crate version is major.minor.patch")
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    /// The release's web page.
    pub page: String,
    /// The `.zip` built for this Mac, if the release has one.
    pub asset: Option<Asset>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Asset {
    pub url: String,
    pub size: u64,
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

/// The release asset's name ends with this: `agentex-v1.2.3-macos-arm64.zip`.
fn asset_suffix(arch: &str) -> String {
    let arch = match arch {
        "aarch64" => "arm64",
        other => other,
    };
    format!("-macos-{arch}.zip")
}

/// Reads GitHub's release JSON, keeping the zip for `arch`.
fn parse_release(json: &str, arch: &str) -> Result<Release> {
    let r: GhRelease = serde_json::from_str(json).context("unexpected release data")?;
    let version = Version::parse(&r.tag_name)
        .ok_or_else(|| anyhow!("the latest release's tag {} is not a version", r.tag_name))?;
    let suffix = asset_suffix(arch);
    let asset = r
        .assets
        .into_iter()
        .find(|a| a.name.ends_with(&suffix))
        .map(|a| Asset {
            url: a.browser_download_url,
            size: a.size,
        });
    Ok(Release {
        version,
        page: r.html_url,
        asset,
    })
}

fn feed_url() -> String {
    std::env::var(FEED_ENV)
        .ok()
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| format!("https://api.github.com/repos/{REPO}/releases/latest"))
}

fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(concat!("agentex/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .build()?)
}

/// The latest published release (drafts and pre-releases don't count).
pub async fn latest() -> Result<Release> {
    let resp = client()?
        .get(feed_url())
        .header("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .context("could not reach GitHub")?;
    match resp.status() {
        s if s.is_success() => {}
        reqwest::StatusCode::NOT_FOUND => bail!("no release published yet"),
        reqwest::StatusCode::FORBIDDEN | reqwest::StatusCode::TOO_MANY_REQUESTS => {
            bail!("GitHub is limiting requests; try again later")
        }
        s => bail!("GitHub answered {s}"),
    }
    parse_release(&resp.text().await?, std::env::consts::ARCH)
}

/// The `.app` this process runs from, if an update can replace it.
pub fn running_bundle() -> Result<PathBuf> {
    let exe = std::env::current_exe()?.canonicalize()?;
    let app = exe
        .ancestors()
        .nth(3)
        .filter(|a| a.extension().is_some_and(|e| e == "app"))
        .ok_or_else(|| anyhow!("agentex isn't running from agentex.app"))?;
    if app.to_string_lossy().contains("/AppTranslocation/") {
        bail!(
            "macOS runs agentex from a temporary copy of the download; move agentex.app to Applications and open it from there"
        );
    }
    let parent = app
        .parent()
        .ok_or_else(|| anyhow!("no folder above {}", app.display()))?;
    // Replacing the bundle means renaming it in its folder.
    let probe = parent.join(format!(".agentex-update-{}", std::process::id()));
    std::fs::write(&probe, b"").with_context(|| format!("can't write to {}", parent.display()))?;
    let _ = std::fs::remove_file(&probe);
    Ok(app.to_path_buf())
}

/// Downloads `release`'s zip into a fresh temporary folder, adding each
/// chunk's size to `progress`, unpacks it and checks the app inside. Returns
/// the unpacked `agentex.app`.
pub async fn download(release: &Release, progress: Arc<AtomicU64>) -> Result<PathBuf> {
    let asset = release
        .asset
        .as_ref()
        .ok_or_else(|| anyhow!("the release has no build for this Mac"))?;
    let dir = std::env::temp_dir().join(format!("agentex-update-{}", release.version));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let zip = dir.join("agentex.zip");

    let mut resp = client()?
        .get(&asset.url)
        .send()
        .await
        .context("could not download the update")?
        .error_for_status()
        .context("could not download the update")?;
    let mut file = tokio::fs::File::create(&zip).await?;
    let mut got = 0u64;
    while let Some(chunk) = resp.chunk().await.context("the download stopped")? {
        tokio::io::AsyncWriteExt::write_all(&mut file, &chunk).await?;
        got += chunk.len() as u64;
        progress.store(got, Ordering::Relaxed);
    }
    tokio::io::AsyncWriteExt::flush(&mut file).await?;
    drop(file);
    if asset.size > 0 && got != asset.size {
        bail!("the download is incomplete ({got} of {} bytes)", asset.size);
    }

    let version = release.version;
    tokio::task::spawn_blocking(move || unpack(&zip, &dir.join("unpacked"), version)).await?
}

/// Unpacks `zip` into `out` and checks that it holds a valid agentex.app of
/// `version`.
fn unpack(zip: &Path, out: &Path, version: Version) -> Result<PathBuf> {
    run(Command::new("/usr/bin/ditto")
        .arg("-x")
        .arg("-k")
        .arg(zip)
        .arg(out))
    .context("could not unpack the update")?;
    let app = out.join("agentex.app");
    if !app.is_dir() {
        bail!("the update has no agentex.app");
    }
    run(Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict"])
        .arg(&app))
    .context("the update's signature is broken")?;
    let plist = app.join("Contents/Info.plist");
    let id = plist_value(&plist, "CFBundleIdentifier")?;
    if id != BUNDLE_ID {
        bail!("the update is not agentex (bundle id {id})");
    }
    let found = plist_value(&plist, "CFBundleShortVersionString")?;
    if Version::parse(&found) != Some(version) {
        bail!("the update says it is version {found}, not {version}");
    }
    Ok(app)
}

fn plist_value(plist: &Path, key: &str) -> Result<String> {
    let out = Command::new("/usr/libexec/PlistBuddy")
        .args(["-c", &format!("Print :{key}")])
        .arg(plist)
        .output()?;
    if !out.status.success() {
        bail!("the update's Info.plist has no {key}");
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn run(cmd: &mut Command) -> Result<()> {
    let out = cmd.stdin(Stdio::null()).output()?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("{}", err.trim());
    }
    Ok(())
}

/// Waits for this process to exit, puts `new` in place of `app` (the old
/// bundle comes back if that fails), and opens it.
const SWAP_SCRIPT: &str = r#"
pid=$1 new=$2 app=$3
i=0
while kill -0 "$pid" 2>/dev/null && [ $i -lt 300 ]; do sleep 0.2; i=$((i + 1)); done
old="$app.old-$$"
if mv "$app" "$old"; then
  if mv "$new" "$app"; then rm -rf "$old"; else mv "$old" "$app"; fi
fi
xattr -dr com.apple.quarantine "$app" 2>/dev/null
open "$app"
"#;

/// Starts the script that replaces `app` with `new` once this process has
/// exited; the caller quits right after.
pub fn swap_after_exit(new: &Path, app: &Path) -> Result<()> {
    use std::os::unix::process::CommandExt;
    Command::new("/bin/sh")
        .args(["-c", SWAP_SCRIPT, "agentex-update"])
        .arg(std::process::id().to_string())
        .arg(new)
        .arg(app)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Its own process group, so it outlives the app.
        .process_group(0)
        .spawn()
        .context("could not start the update")?;
    Ok(())
}

/// What the updater knows.
#[derive(Clone, Debug)]
pub enum State {
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    Downloading {
        release: Release,
        got: Arc<AtomicU64>,
    },
    /// Downloaded and checked: restarting installs it.
    Ready {
        release: Release,
        app: PathBuf,
    },
    /// The last check or download failed; `release` when it was a download.
    Failed {
        error: String,
        release: Option<Release>,
    },
}

/// Checks for, downloads and installs updates; shared by the sidebar and
/// Settings › About.
pub struct Updater {
    rt: tokio::runtime::Handle,
    pub state: State,
    /// Look by itself, at launch and every few hours.
    pub auto: bool,
    /// When the last check finished.
    pub checked_at: Option<chrono::DateTime<chrono::Local>>,
    generation: u64,
    _auto_task: Option<Task<()>>,
    _task: Option<Task<()>>,
}

impl Updater {
    pub fn new(rt: tokio::runtime::Handle, auto: bool, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            rt,
            state: State::Idle,
            auto,
            checked_at: None,
            generation: 0,
            _auto_task: None,
            _task: None,
        };
        this.schedule(cx);
        this
    }

    pub fn current() -> Version {
        Version::current()
    }

    /// Whether this copy can update itself: only a bundled app can.
    pub fn installable() -> bool {
        launch::is_bundled()
    }

    /// The release the sidebar offers, while there is one to offer.
    pub fn offered(&self) -> Option<&Release> {
        match &self.state {
            State::Available(r) | State::Downloading { release: r, .. } => Some(r),
            State::Ready { release, .. } => Some(release),
            State::Failed {
                release: Some(r), ..
            } => Some(r),
            _ => None,
        }
    }

    /// (Re)starts the automatic checks: now, then every few hours. Only the
    /// bundled app checks by itself.
    fn schedule(&mut self, cx: &mut Context<Self>) {
        self._auto_task = (self.auto && Self::installable()).then(|| {
            cx.spawn(async move |this, cx| {
                loop {
                    let ok = this.update(cx, |this, cx| this.check(false, cx)).is_ok();
                    if !ok {
                        break;
                    }
                    cx.background_executor().timer(CHECK_EVERY).await;
                }
            })
        });
    }

    pub fn set_auto(&mut self, on: bool, cx: &mut Context<Self>) -> Result<()> {
        agentex_core::Config::save_check_updates(on)?;
        self.auto = on;
        self.schedule(cx);
        cx.notify();
        Ok(())
    }

    /// Asks GitHub for the latest release. An automatic check stays quiet
    /// when it fails, and leaves a download in progress or done alone.
    pub fn check(&mut self, manual: bool, cx: &mut Context<Self>) {
        match self.state {
            State::Checking | State::Downloading { .. } | State::Ready { .. } => return,
            _ => {}
        }
        self.generation += 1;
        let generation = self.generation;
        let before = std::mem::replace(&mut self.state, State::Checking);
        let job = self.rt.spawn(latest());
        self._task = Some(cx.spawn(async move |this, cx| {
            let result = job.await.map_err(anyhow::Error::from).and_then(|r| r);
            let _ = this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.checked_at = Some(chrono::Local::now());
                this.state = match result {
                    Ok(r) if r.version > Version::current() => State::Available(r),
                    Ok(_) => State::UpToDate,
                    Err(e) if manual => State::Failed {
                        error: format!("{e:#}"),
                        release: None,
                    },
                    Err(_) => match before {
                        State::Checking => State::Idle,
                        other => other,
                    },
                };
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Downloads the offered release; a copy that can't update itself opens
    /// the release page instead.
    pub fn download(&mut self, cx: &mut Context<Self>) {
        let Some(release) = self.offered().cloned() else {
            return;
        };
        if matches!(self.state, State::Downloading { .. } | State::Ready { .. }) {
            return;
        }
        if let Err(e) = running_bundle() {
            if !Self::installable() {
                cx.open_url(&release.page);
                return;
            }
            self.state = State::Failed {
                error: format!("{e:#}"),
                release: Some(release),
            };
            cx.notify();
            return;
        }
        self.generation += 1;
        let generation = self.generation;
        let got = Arc::new(AtomicU64::new(0));
        self.state = State::Downloading {
            release: release.clone(),
            got: got.clone(),
        };
        let job = {
            let (release, got) = (release.clone(), got);
            self.rt.spawn(async move { download(&release, got).await })
        };
        self._task = Some(cx.spawn(async move |this, cx| {
            // Redraw the progress while it downloads.
            let ticker = {
                let this = this.clone();
                let cx = cx.clone();
                cx.spawn(async move |cx| {
                    loop {
                        cx.background_executor()
                            .timer(Duration::from_millis(250))
                            .await;
                        if this.update(cx, |_, cx| cx.notify()).is_err() {
                            break;
                        }
                    }
                })
            };
            let result = job.await.map_err(anyhow::Error::from).and_then(|r| r);
            drop(ticker);
            let _ = this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.state = match result {
                    Ok(app) => State::Ready { release, app },
                    Err(e) => State::Failed {
                        error: format!("{e:#}"),
                        release: Some(release),
                    },
                };
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Installs the downloaded update: quits, and the swap script opens the
    /// new version.
    pub fn restart(&mut self, cx: &mut App) {
        let State::Ready { release, app } = &self.state else {
            return;
        };
        let result = running_bundle().and_then(|target| swap_after_exit(app, &target));
        match result {
            Ok(()) => cx.quit(),
            Err(e) => {
                self.state = State::Failed {
                    error: format!("{e:#}"),
                    release: Some(release.clone()),
                }
            }
        }
    }
}

/// `bytes` as megabytes, for the download's progress.
pub fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_000_000.)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_parse_and_compare() {
        assert_eq!(Version::parse("v1.2.3"), Some(Version(1, 2, 3)));
        assert_eq!(Version::parse("0.10.0"), Some(Version(0, 10, 0)));
        assert_eq!(Version::parse("v2"), Some(Version(2, 0, 0)));
        assert_eq!(Version::parse("v1.2.3-beta.1"), Some(Version(1, 2, 3)));
        assert_eq!(Version::parse("nightly"), None);
        assert_eq!(Version::parse("1.2.3.4"), None);
        assert!(Version::parse("v0.10.0") > Version::parse("v0.9.9"));
        assert!(Version::parse("v1.0.0") > Version::parse("v0.99.0"));
        assert_eq!(Version::current().to_string(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn release_keeps_this_macs_zip() {
        let json = r#"{
            "tag_name": "v0.2.0",
            "html_url": "https://github.com/abelcondev/agentex/releases/tag/v0.2.0",
            "body": "notes",
            "assets": [
                {"name": "agentex-v0.2.0-macos-arm64.dmg", "browser_download_url": "https://x/dmg", "size": 5},
                {"name": "agentex-v0.2.0-macos-arm64.zip", "browser_download_url": "https://x/arm.zip", "size": 7},
                {"name": "agentex-v0.2.0-macos-x86_64.zip", "browser_download_url": "https://x/intel.zip", "size": 9}
            ]
        }"#;
        let r = parse_release(json, "aarch64").unwrap();
        assert_eq!(r.version, Version(0, 2, 0));
        assert_eq!(
            r.asset,
            Some(Asset {
                url: "https://x/arm.zip".into(),
                size: 7
            })
        );
        let intel = parse_release(json, "x86_64").unwrap();
        assert_eq!(intel.asset.unwrap().url, "https://x/intel.zip");
        let r = parse_release(&json.replace("arm64.zip", "arm64.tar"), "aarch64").unwrap();
        assert_eq!(r.asset, None);
        assert!(parse_release(&json.replace("v0.2.0\"", "latest\""), "aarch64").is_err());
    }

    #[test]
    fn swap_script_replaces_the_app_and_keeps_it_on_failure() {
        let dir = std::env::temp_dir().join(format!("agentex-swap-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("old.app")).unwrap();
        std::fs::write(dir.join("old.app/v"), "1").unwrap();
        std::fs::create_dir_all(dir.join("new.app")).unwrap();
        std::fs::write(dir.join("new.app/v"), "2").unwrap();
        // `open` is replaced so the test opens nothing.
        let script = SWAP_SCRIPT.replace("open \"$app\"", "true");
        let swap = |new: &Path| {
            let status = Command::new("/bin/sh")
                .args(["-c", &script, "t", "999999999"])
                .arg(new)
                .arg(dir.join("old.app"))
                .status()
                .unwrap();
            assert!(status.success());
        };
        swap(&dir.join("new.app"));
        assert_eq!(std::fs::read_to_string(dir.join("old.app/v")).unwrap(), "2");
        assert!(!dir.join("new.app").exists());
        // A missing new bundle: the installed one stays.
        swap(&dir.join("gone.app"));
        assert_eq!(std::fs::read_to_string(dir.join("old.app/v")).unwrap(), "2");
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(left.len(), 1, "no backup left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
