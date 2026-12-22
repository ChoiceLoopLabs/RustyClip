//! Conservative, non-injecting game identification from the foreground HWND.
//! No window titles, user paths, process lists or screenshots are retained in
//! clip metadata. Supported launcher metadata and explicit local mappings supply only game IDs/names.
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    fs,
    io::{Read, Seek, SeekFrom, Write},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::MetadataExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Component, Path, PathBuf, Prefix},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{HANDLE, HWND, RECT, STILL_ACTIVE, WAIT_TIMEOUT},
    Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, SelectObject,
        BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
    },
    Storage::{FileSystem::GetDriveTypeW, Packaging::Appx::GetPackageFamilyName},
    System::Threading::{
        GetExitCodeProcess, OpenProcess, QueryFullProcessImageNameW, WaitForSingleObject,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    },
    UI::{
        Shell::ExtractIconExW,
        WindowsAndMessaging::{
            DestroyIcon, DrawIconEx, GetClientRect, GetForegroundWindow, GetWindowTextW,
            GetWindowThreadProcessId, IsIconic, IsWindowVisible, DI_NORMAL, HICON,
        },
    },
};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GameInfo {
    pub id: String,
    pub title: String,
    pub art_key: String,
}
impl Default for GameInfo {
    fn default() -> Self {
        Self::new("desktop", "Desktop")
    }
}
impl GameInfo {
    fn new(id: impl Into<String>, title: impl Into<String>) -> Self {
        let id = id.into();
        Self {
            art_key: id.clone(),
            id,
            title: title.into(),
        }
    }
}

const POLL_INTERVAL: Duration = Duration::from_secs(1);
const WINDOW_HINT_TTL: Duration = Duration::from_secs(90);
static WINDOW_HINT_ID: AtomicU64 = AtomicU64::new(1);
const DESKTOP_GRACE: Duration = Duration::from_secs(8);
const MANIFEST_LIMIT: u64 = 128 * 1024;
const CACHE_TTL: Duration = Duration::from_secs(60);
const LOCAL_MAPPING_LIMIT: usize = 256;
const GDK_ANCESTOR_LIMIT: usize = 6;
const EPIC_ENTRY_LIMIT: usize = 512;
const EPIC_SCAN_BYTES: usize = 8 * 1024 * 1024;
const STEAM_SCAN_BYTES: usize = 16 * 1024 * 1024;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const ICON_SIZE: usize = 48;
const ICON_BYTES: usize = ICON_SIZE * ICON_SIZE * 4;
const ICON_FILE_LIMIT: u64 = 64 * 1024;
const ICON_RETRY: Duration = Duration::from_secs(300);

/// Create on a background worker; poll at any frequency. Native work is
/// throttled, and recognized games must be observed twice before switching.
pub struct Detector {
    current: GameInfo,
    pending: Option<GameInfo>,
    last_poll: Option<Instant>,
    last_game: Option<Instant>,
    steam_cache: HashMap<PathBuf, (Instant, Option<GameInfo>)>,
    epic_cache: EpicCache,
    gdk_cache: HashMap<PathBuf, (Instant, Option<GameInfo>)>,
    custom: CustomCache,
    icon_source: Option<PathBuf>,
    foreground: Option<Arc<ForegroundProcess>>,
    confirmed_process: Option<Arc<ForegroundProcess>>,
    suggested_window: Option<DetectedWindow>,
    icons: HashMap<String, (Instant, Option<PathBuf>)>,
}
impl Default for Detector {
    fn default() -> Self {
        Self {
            current: GameInfo::default(),
            pending: None,
            last_poll: None,
            last_game: None,
            steam_cache: HashMap::new(),
            epic_cache: EpicCache::default(),
            gdk_cache: HashMap::new(),
            custom: CustomCache::default(),
            icon_source: None,
            foreground: None,
            confirmed_process: None,
            suggested_window: None,
            icons: HashMap::new(),
        }
    }
}
impl Detector {
    pub fn poll(&mut self) -> GameInfo {
        let now = Instant::now();
        if self
            .last_poll
            .is_some_and(|t| now.duration_since(t) < POLL_INTERVAL)
        {
            return self.current.clone();
        }
        self.last_poll = Some(now);
        // At most two process handles: the current foreground and the last
        // confirmed game. The latter enables immediate exit detection while
        // Alt+Tabbed, without scanning running processes or retaining PIDs alone.
        if self.confirmed_process.as_ref().is_some_and(|p| !p.alive()) {
            self.clear_game();
        }
        let identity = foreground_window();
        let foreground = identity.and_then(|(_, pid)| {
            self.foreground
                .iter()
                .chain(self.confirmed_process.iter())
                .find(|process| process.pid == pid && process.alive())
                .cloned()
                .or_else(|| ForegroundProcess::open(pid).map(Arc::new))
        });
        self.foreground = foreground.clone();
        let identified = foreground.and_then(|foreground| {
            self.classify(&foreground.image, foreground.family.as_deref(), now)
                .map(|game| (game, foreground))
        });
        self.observe(identified.as_ref().map(|(game, _)| game.clone()), now);
        if self
            .suggested_window
            .as_ref()
            .is_some_and(|window| !window.available())
        {
            self.suggested_window = None;
        }
        // A non-game Alt+Tab does not invalidate a still-visible recognized target.
        // Another recognized foreground game, however, must reconfirm before offering
        // a different window. No capture is started or reloaded by this observation.
        if let Some((game, process)) = identified.as_ref() {
            if game == &self.current {
                if let Some((hwnd, pid)) = identity.filter(|(hwnd, pid)| {
                    *pid == process.pid
                        && unsafe { GetForegroundWindow() } as usize == *hwnd
                        && visible_window(*hwnd, *pid)
                }) {
                    if let Some(window) = self
                        .suggested_window
                        .as_mut()
                        .filter(|w| w.hwnd == hwnd && w.process.pid == pid && w.game == *game)
                    {
                        window.last_foreground = now;
                    } else {
                        self.suggested_window = Some(DetectedWindow {
                            id: WINDOW_HINT_ID.fetch_add(1, Ordering::Relaxed),
                            game: game.clone(),
                            process: process.clone(),
                            hwnd,
                            last_foreground: now,
                        });
                    }
                }
            } else {
                self.suggested_window = None;
            }
        }
        if self.current.id == "desktop" {
            self.icon_source = None;
            self.confirmed_process = None;
        } else if let Some((game, process)) = identified {
            if game == self.current {
                // Only retain the confirmed game's image; unrelated foreground
                // apps and tentative games must not overwrite this icon source.
                self.icon_source = Some(process.image.clone());
                self.confirmed_process = Some(process);
            }
        }
        self.current.clone()
    }

    /// A recognized, still-visible window suggestion only; never a capture command.
    pub(crate) fn suggested_window(&self) -> Option<DetectedWindow> {
        self.suggested_window
            .as_ref()
            .filter(|w| w.available())
            .cloned()
    }

    /// Best-effort native executable icon for the confirmed game. Call from the
    /// same blocking worker as poll, never the UI render or recorder thread.
    /// A valid cached icon wins; failures are negatively cached for five minutes.
    pub fn icon_for_current(&mut self, cache: &Path) -> Option<PathBuf> {
        let source = self.icon_source.as_deref()?;
        let key = icon_cache_key(&self.current.id)?;
        if let Some((attempt, path)) = self.icons.get(&key) {
            if attempt.elapsed() < ICON_RETRY {
                return path.clone();
            }
        }
        let path = resolve_local_icon(cache, &key, source);
        if self.icons.len() >= 64 {
            self.icons.clear();
        }
        self.icons.insert(key, (Instant::now(), path.clone()));
        path
    }

    fn clear_game(&mut self) {
        self.current = GameInfo::default();
        self.pending = None;
        self.last_game = None;
        self.icon_source = None;
        self.confirmed_process = None;
    }

    fn observe(&mut self, candidate: Option<GameInfo>, now: Instant) {
        match candidate {
            Some(game) => {
                if game == self.current {
                    self.last_game = Some(now);
                    self.pending = None;
                } else if self.pending.as_ref() == Some(&game) {
                    self.current = game;
                    self.last_game = Some(now);
                    self.pending = None;
                } else {
                    self.pending = Some(game);
                    // A stream of different tentative games is not proof that the
                    // previous game is still in the foreground. Preserve the grace
                    // window, then clear stale display/history until confirmation.
                    if self
                        .last_game
                        .is_some_and(|t| now.duration_since(t) >= DESKTOP_GRACE)
                    {
                        self.current = GameInfo::default();
                        self.last_game = None;
                    }
                }
            }
            None => {
                self.pending = None;
                if self
                    .last_game
                    .is_none_or(|t| now.duration_since(t) >= DESKTOP_GRACE)
                {
                    self.current = GameInfo::default();
                    self.last_game = None;
                }
            }
        }
    }

    fn classify(&mut self, image: &Path, family: Option<&str>, now: Instant) -> Option<GameInfo> {
        let exe = image.file_name()?.to_str()?.to_ascii_lowercase();
        if excluded_executable(&exe) {
            return None;
        }
        if let Some(game) = self.custom.classify(image, family, now) {
            return Some(game);
        }
        if let Some(mut game) = family
            .and_then(|family| known_package_game(family, &exe))
            .or_else(|| known_game(&exe))
        {
            if !game.art_key.starts_with("steam:") {
                // Keep canonical cross-launcher identity, but use an unambiguous,
                // matching Steam install title/ID to resolve otherwise missing art.
                if let Some(steam) = self.classify_steam(image, now) {
                    enrich_known_steam(&mut game, &steam);
                }
            }
            return Some(game);
        }
        // Only inspect Steam app manifests if the foreground executable is
        // inside a Steam common/<installdir> installation. No library scanning.
        self.classify_steam(image, now)
            .or_else(|| self.epic_cache.classify(image, now))
            .or_else(|| self.classify_gdk(image, now))
    }

    fn classify_gdk(&mut self, image: &Path, now: Instant) -> Option<GameInfo> {
        epic_absolute_key(image)?;
        if let Some((checked, game)) = self.gdk_cache.get(image) {
            if now.duration_since(*checked) < CACHE_TTL {
                return game.clone();
            }
        }
        let game = read_gdk_manifest(image);
        if self.gdk_cache.len() >= 64 {
            self.gdk_cache.clear();
        }
        self.gdk_cache.insert(image.to_owned(), (now, game.clone()));
        game
    }

    fn classify_steam(&mut self, image: &Path, now: Instant) -> Option<GameInfo> {
        let (steamapps, dir) = steam_install_dir(image)?;
        let key = dir.to_path_buf();
        if let Some((checked, game)) = self.steam_cache.get(&key) {
            if now.duration_since(*checked) < CACHE_TTL {
                return game.clone();
            }
        }
        let game = read_steam_manifest(steamapps, dir.file_name()?);
        // Keep cache memory bounded. Game detection never stores paths on disk.
        if self.steam_cache.len() >= 32 {
            self.steam_cache.clear();
        }
        self.steam_cache.insert(key, (now, game.clone()));
        game
    }
}

struct ForegroundProcess {
    pid: u32,
    handle: OwnedHandle,
    can_wait: bool,
    image: PathBuf,
    family: Option<String>,
}

impl ForegroundProcess {
    fn alive(&self) -> bool {
        let handle = self.handle.as_raw_handle();
        if self.can_wait {
            // A signaled process is terminated even when it exited with code 259.
            return unsafe { WaitForSingleObject(handle, 0) } == WAIT_TIMEOUT;
        }
        let mut exit_code = 0;
        // Fallback when synchronization access was denied by the OS.
        (unsafe { GetExitCodeProcess(handle, &mut exit_code) != 0 })
            && exit_code == STILL_ACTIVE as u32
    }

    fn open(pid: u32) -> Option<Self> {
        // Synchronization is read-only. Retain the old limited-query fallback,
        // never request VM read, terminate, inject or elevated permissions.
        let mut process = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid,
            )
        };
        let can_wait = !process.is_null();
        if !can_wait {
            process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        }
        if process.is_null() {
            return None;
        }
        // OpenProcess returns an owned kernel handle; OwnedHandle closes it on
        // every early-return and is safe to move between blocking worker threads.
        let handle = unsafe { OwnedHandle::from_raw_handle(process) };
        let mut image = vec![0u16; 32768];
        let mut size = image.len() as u32;
        let ok = unsafe { QueryFullProcessImageNameW(process, 0, image.as_mut_ptr(), &mut size) };
        if ok == 0 || size == 0 || size as usize > image.len() {
            return None;
        }
        let result = Self {
            pid,
            handle,
            can_wait,
            image: PathBuf::from(OsString::from_wide(&image[..size as usize])),
            family: foreground_package_family(process),
        };
        result.alive().then_some(result)
    }
}

/// Query only the foreground process. Package identity is version-independent;
/// ordinary Windows applications are never considered games solely for having it.
fn foreground_package_family(process: HANDLE) -> Option<String> {
    let mut buffer = [0u16; 128];
    let mut size = buffer.len() as u32;
    // GetPackageFamilyName is permitted with PROCESS_QUERY_LIMITED_INFORMATION.
    let status = unsafe { GetPackageFamilyName(process, &mut size, buffer.as_mut_ptr()) };
    if status != 0 || size < 2 || size as usize > buffer.len() || buffer[size as usize - 1] != 0 {
        return None;
    }
    let family = String::from_utf16(&buffer[..size as usize - 1]).ok()?;
    package_family_key(&family)
}

fn foreground_window() -> Option<(usize, u32)> {
    // All HWND/PID operations are read-only; no process injection or elevation.
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_null() {
        return None;
    }
    let mut pid = 0u32;
    if unsafe { GetWindowThreadProcessId(hwnd, &mut pid) } == 0
        || pid == 0
        || pid == std::process::id()
    {
        return None;
    }
    Some((hwnd as usize, pid))
}

/// This target is retained only in the tray process's memory, with an owned
/// process identity to avoid PID reuse. Never derive Serialize or Debug: raw
/// HWNDs, process paths and titles must not enter snapshots or diagnostics.
#[derive(Clone)]
pub(crate) struct DetectedWindow {
    id: u64,
    game: GameInfo,
    process: Arc<ForegroundProcess>,
    hwnd: usize,
    last_foreground: Instant,
}
impl DetectedWindow {
    pub(crate) fn hint(&self) -> crate::ui_model::DetectedWindowHint {
        crate::ui_model::DetectedWindowHint {
            id: self.id,
            game_title: self.game.title.clone(),
        }
    }

    pub(crate) fn available(&self) -> bool {
        self.last_foreground.elapsed() < WINDOW_HINT_TTL
            && self.process.alive()
            && visible_window(self.hwnd, self.process.pid)
    }

    /// Read the exact native title only after the user explicitly selects the
    /// suggestion. The regular recorder resolver must find exactly this HWND/PID,
    /// without ambiguity, before it can populate the draft.
    pub(crate) fn select(&self, id: u64) -> Option<(String, String)> {
        if id != self.id || !self.available() {
            return None;
        }
        let mut title = [0u16; 258];
        let n =
            unsafe { GetWindowTextW(self.hwnd as HWND, title.as_mut_ptr(), title.len() as i32) };
        if n <= 0 || n as usize > 256 {
            return None;
        }
        let title = String::from_utf16(&title[..n as usize]).ok()?;
        let exe = self.process.image.file_name()?.to_str()?.to_owned();
        if title.trim().is_empty()
            || title.chars().any(char::is_control)
            || exe.is_empty()
            || exe.encode_utf16().count() > 128
        {
            return None;
        }
        if !crate::buffer::verify_detected_window(&title, &exe, self.hwnd, self.process.pid)
            || !self.available()
        {
            return None;
        }
        Some((title, exe))
    }
}

fn visible_window(hwnd: usize, pid: u32) -> bool {
    if hwnd == 0 {
        return false;
    }
    let hwnd = hwnd as HWND;
    let mut current_pid = 0;
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut current_pid) != 0
            && current_pid == pid
            && IsWindowVisible(hwnd) != 0
            && IsIconic(hwnd) == 0
            && GetClientRect(hwnd, &mut rect) != 0
            && rect.right > rect.left
            && rect.bottom > rect.top
    }
}

fn excluded_executable(exe: &str) -> bool {
    matches!(
        exe,
        "steam.exe"
            | "steamwebhelper.exe"
            | "epicgameslauncher.exe"
            | "eadesktop.exe"
            | "ealauncher.exe"
            | "riotclientservices.exe"
            | "riotclientux.exe"
            | "battle.net.exe"
            | "ubisoftconnect.exe"
            | "upc.exe"
            | "goggalaxy.exe"
            | "galaxyclient.exe"
            | "launcher.exe"
            | "launch.exe"
            | "setup.exe"
            | "uninstall.exe"
            | "updater.exe"
            | "explorer.exe"
            | "msedge.exe"
            | "chrome.exe"
            | "firefox.exe"
            | "discord.exe"
            | "robloxstudiobeta.exe"
            | "robloxplayerlauncher.exe"
            | "rimfall clip.exe"
            | "rustyclip.exe"
            | "rimfall-clip.exe"
            | "ffmpeg.exe"
            | "ffplay.exe"
            | "applicationframehost.exe"
            | "gamingservices.exe"
            | "gamingservicesnet.exe"
            | "gamingapp.exe"
            | "xboxpcapp.exe"
            | "gamelaunchhelper.exe"
            | "gamebar.exe"
            | "gamebarftserver.exe"
            | "msedgewebview2.exe"
            | "opera.exe"
            | "brave.exe"
            | "vivaldi.exe"
            | "notepad.exe"
            | "obs64.exe"
            | "spotify.exe"
            | "taskmgr.exe"
            | "origin.exe"
            | "originwebhelperservice.exe"
            | "eabackgroundservice.exe"
            | "ubisoftgamelauncher.exe"
            | "ubisoftgamelauncher64.exe"
            | "agent.exe"
            | "battle.net helper.exe"
            | "minecraftlauncher.exe"
            | "unity.exe"
            | "unrealeditor.exe"
            | "ue4editor.exe"
            | "ue5editor.exe"
            | "easyanticheat.exe"
            | "easyanticheat_eos.exe"
            | "beservice.exe"
    ) || exe.contains("crashreport")
        || exe.contains("crashhandler")
        || exe.contains("uninstall")
        || exe.contains("redistributable")
        || exe.contains("launcher")
        || exe.contains("bootstrap")
        || exe.contains("installer")
        || exe.contains("unrealeditor")
        || exe.contains("anticheat")
        || exe.contains("battleye")
}

fn known_game(exe: &str) -> Option<GameInfo> {
    let (id, title) = match exe {
        "robloxplayerbeta.exe" => ("roblox", "Roblox"),
        "efootball.exe" | "pes2021.exe" => ("efootball", "eFootball"),
        "rocketleague.exe" => ("rocket-league", "Rocket League"),
        "fm.exe" | "footballmanager.exe" | "footballmanager2027.exe" => {
            ("football-manager", "Football Manager")
        }
        "valorant-win64-shipping.exe" => ("valorant", "VALORANT"),
        "league of legends.exe" => ("league-of-legends", "League of Legends"),
        "fortniteclient-win64-shipping.exe" => ("fortnite", "Fortnite"),
        "cs2.exe" => ("counter-strike-2", "Counter-Strike 2"),
        "gta5.exe" | "gta5_enhanced.exe" => ("gta-v", "Grand Theft Auto V"),
        "overwatch.exe" => ("overwatch", "Overwatch"),
        "minecraft.windows.exe" => ("minecraft-bedrock", "Minecraft"),
        "starrail.exe" => ("honkai-star-rail", "Honkai: Star Rail"),
        "genshinimpact.exe" | "yuanshen.exe" => ("genshin-impact", "Genshin Impact"),
        "r5apex.exe" | "r5apex_dx12.exe" => ("apex-legends", "Apex Legends"),
        // Distinctive retail gameplay executables, not arbitrary publisher folders,
        // launcher windows, generic Game.exe, javaw.exe, or anti-cheat helpers.
        "fc24.exe" => ("ea-fc24", "EA Sports FC 24"),
        "fc25.exe" => ("ea-fc25", "EA Sports FC 25"),
        "fc26.exe" => ("ea-fc26", "EA Sports FC 26"),
        "fifa23.exe" => ("fifa23", "FIFA 23"),
        "bf2042.exe" => ("battlefield-2042", "Battlefield 2042"),
        "bf1.exe" => ("battlefield-1", "Battlefield 1"),
        "bfv.exe" => ("battlefield-v", "Battlefield V"),
        "nfsunbound.exe" => ("nfs-unbound", "Need for Speed Unbound"),
        "nfsheat.exe" => ("nfs-heat", "Need for Speed Heat"),
        "ts4_x64.exe" | "ts4_dx9_x64.exe" => ("the-sims-4", "The Sims 4"),
        "rainbowsix.exe" | "rainbowsix_vulkan.exe" | "rainbowsix_dx12.exe" => {
            ("rainbow-six-siege", "Rainbow Six Siege")
        }
        "acvalhalla.exe" => ("ac-valhalla", "Assassin's Creed Valhalla"),
        "acmirage.exe" => ("ac-mirage", "Assassin's Creed Mirage"),
        "acodyssey.exe" => ("ac-odyssey", "Assassin's Creed Odyssey"),
        "acorigins.exe" => ("ac-origins", "Assassin's Creed Origins"),
        "farcry5.exe" => ("far-cry-5", "Far Cry 5"),
        "farcry6.exe" => ("far-cry-6", "Far Cry 6"),
        "thedivision2.exe" => ("the-division-2", "The Division 2"),
        "diablo iv.exe" => ("diablo-4", "Diablo IV"),
        "diablo iii.exe" | "diablo iii64.exe" => ("diablo-3", "Diablo III"),
        "wow.exe" => ("world-of-warcraft", "World of Warcraft"),
        "wowclassic.exe" => ("world-of-warcraft-classic", "World of Warcraft Classic"),
        "sc2.exe" | "sc2_x64.exe" => ("starcraft-2", "StarCraft II"),
        "hearthstone.exe" => ("hearthstone", "Hearthstone"),
        "forzahorizon4.exe" => ("forza-horizon-4", "Forza Horizon 4"),
        "forzahorizon5.exe" => ("forza-horizon-5", "Forza Horizon 5"),
        "haloinfinite.exe" => ("halo-infinite", "Halo Infinite"),
        "sotgame.exe" | "sotgame-win64-shipping.exe" => ("sea-of-thieves", "Sea of Thieves"),
        "cyberpunk2077.exe" => ("cyberpunk-2077", "Cyberpunk 2077"),
        "eldenring.exe" => ("elden-ring", "ELDEN RING"),
        "bg3.exe" | "bg3_dx11.exe" => ("baldurs-gate-3", "Baldur's Gate 3"),
        "dota2.exe" => ("dota-2", "Dota 2"),
        "helldivers2.exe" => ("helldivers-2", "HELLDIVERS 2"),
        "tslgame.exe" => ("pubg", "PUBG: BATTLEGROUNDS"),
        "ffxiv_dx11.exe" => ("final-fantasy-14", "FINAL FANTASY XIV"),
        "pathofexile_x64.exe" | "pathofexilesteam.exe" | "pathofexile.exe" => {
            ("path-of-exile", "Path of Exile")
        }
        "warframe.x64.exe" => ("warframe", "Warframe"),
        _ => return None,
    };
    let mut game = GameInfo::new(id, title);
    // Canonical public Steam artwork IDs for known cross-launcher games.
    game.art_key = match game.id.as_str() {
        "efootball" if exe == "efootball.exe" => "steam:1665460".into(),
        "rocket-league" => "steam:252950".into(),
        "counter-strike-2" => "steam:730".into(),
        _ => game.art_key,
    };
    Some(game)
}

fn enrich_known_steam(game: &mut GameInfo, steam: &GameInfo) {
    if !steam.id.strip_prefix("steam:").is_some_and(valid_steam_id) || steam.art_key != steam.id {
        return;
    }
    let title_matches = steam.title.eq_ignore_ascii_case(&game.title);
    // The curated FM executable name is shared by annual releases. Accept a
    // version-specific official title only when its suffix is just a game year,
    // not e.g. an editor or unrelated app in a shared install directory.
    let fm_year = game.id == "football-manager"
        && steam
            .title
            .to_ascii_lowercase()
            .strip_prefix("football manager ")
            .is_some_and(|year| {
                year.len() == 4
                    && year.bytes().all(|c| c.is_ascii_digit())
                    && year
                        .parse::<u32>()
                        .is_ok_and(|n| (2000..=2099).contains(&n))
            });
    if title_matches || fm_year {
        game.art_key = steam.art_key.clone();
        if fm_year {
            game.title = steam.title.clone();
        }
    }
}

fn eq_name(value: Option<&OsStr>, expected: &str) -> bool {
    value
        .and_then(OsStr::to_str)
        .is_some_and(|s| s.eq_ignore_ascii_case(expected))
}

fn steam_install_dir(image: &Path) -> Option<(&Path, &Path)> {
    for dir in image.parent()?.ancestors() {
        let Some(common) = dir.parent() else {
            continue;
        };
        let Some(steamapps) = common.parent() else {
            continue;
        };
        if eq_name(common.file_name(), "common") && eq_name(steamapps.file_name(), "steamapps") {
            return Some((steamapps, dir));
        }
    }
    None
}

fn read_steam_manifest(steamapps: &Path, install_dir: &OsStr) -> Option<GameInfo> {
    ordinary_local_directory(steamapps)?;
    let install_dir = install_dir.to_str()?;
    // Bound the entire read, not only individual files. A manifest can share an
    // install directory with another app; never let first filesystem order win.
    let mut matched: Option<GameInfo> = None;
    let mut remaining = STEAM_SCAN_BYTES;
    for (index, entry) in fs::read_dir(steamapps).ok()?.enumerate() {
        if index >= 2048 || remaining == 0 {
            return None;
        }
        let Ok(entry) = entry else { continue };
        let filename = entry.file_name();
        let Some(filename) = filename.to_str() else {
            continue;
        };
        let Some(id) = filename
            .strip_prefix("appmanifest_")
            .and_then(|n| n.strip_suffix(".acf"))
        else {
            continue;
        };
        if !valid_steam_id(id) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = path.symlink_metadata() else {
            continue;
        };
        if !meta.is_file()
            || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || meta.len() == 0
            || meta.len() > MANIFEST_LIMIT
        {
            continue;
        }
        if meta.len() > remaining as u64 {
            return None;
        }
        let Ok(file) = fs::File::open(path) else {
            continue;
        };
        let mut bytes = Vec::new();
        let read = file
            .take((MANIFEST_LIMIT + 1).min(remaining as u64))
            .read_to_end(&mut bytes);
        remaining = remaining.saturating_sub(bytes.len());
        if read.is_err() || bytes.len() as u64 != meta.len() {
            continue;
        }
        let Ok(source) = std::str::from_utf8(&bytes) else {
            continue;
        };
        if let Some(game) = parse_manifest(source, id, install_dir) {
            if matched.as_ref().is_some_and(|first| first != &game) {
                return None;
            }
            matched = Some(game);
        }
    }
    matched
}

/// Local Epic launcher metadata is best effort. Only a positively identified
/// complete game with an exact launcher executable match may enter the cache.
/// No launch arguments, URLs, external paths, or metadata other than the title
/// and sanitized catalog identifier are published or persisted by this detector.
#[derive(Default)]
struct EpicCache {
    checked: Option<Instant>,
    entries: HashMap<String, Option<GameInfo>>,
}
impl EpicCache {
    fn classify(&mut self, image: &Path, now: Instant) -> Option<GameInfo> {
        let key = epic_absolute_key(image)?;
        if self
            .checked
            .is_none_or(|t| now.duration_since(t) >= CACHE_TTL)
        {
            self.entries = epic_manifest_directory()
                .map_or_else(HashMap::new, |dir| read_epic_manifest_dir(&dir));
            self.checked = Some(now);
        }
        self.entries.get(&key).cloned().flatten()
    }
}

fn epic_manifest_directory() -> Option<PathBuf> {
    let root = PathBuf::from(std::env::var_os("ProgramData")?);
    // Reject UNC/network syntax, relative paths and traversal in the environment root.
    epic_absolute_key(&root)?;
    Some(root.join(r"Epic\EpicGamesLauncher\Data\Manifests"))
}

/// Canonical lexical key for absolute DOS-drive paths. This deliberately does
/// not resolve symbolic links, network paths or aliases, or open any executable.
/// No prefix or directory-only match is made.
fn epic_absolute_key(path: &Path) -> Option<String> {
    let mut parts = path.components();
    let Component::Prefix(prefix) = parts.next()? else {
        return None;
    };
    let drive = match prefix.kind() {
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => letter,
        _ => return None,
    };
    if parts.next()? != Component::RootDir {
        return None;
    }
    let mut key = String::new();
    key.push(char::from(drive.to_ascii_lowercase()));
    key.push(':');
    for component in parts {
        let Component::Normal(name) = component else {
            return None;
        };
        let component = safe_epic_path_component(name)?;
        key.push('\\');
        key.push_str(&component.to_lowercase());
    }
    Some(key)
}

fn safe_epic_path_component(name: &OsStr) -> Option<&str> {
    let value = name.to_str()?;
    (!value.is_empty()
        && !value.contains([':', '/', '\\', '\0'])
        && !value.ends_with(['.', ' '])
        && !value.chars().any(char::is_control))
    .then_some(value)
}

fn epic_launch_key(install: &Path, launch: &Path) -> Option<String> {
    let mut key = epic_absolute_key(install)?;
    // An empty install directory, drive root or absolute launch path is not a game.
    if key.len() <= 2 || launch.as_os_str().is_empty() {
        return None;
    }
    for component in launch.components() {
        let Component::Normal(name) = component else {
            return None;
        };
        let component = safe_epic_path_component(name)?;
        key.push('\\');
        key.push_str(&component.to_lowercase());
    }
    (launch.extension()?.to_str()?.eq_ignore_ascii_case("exe")).then_some(key)
}

fn valid_epic_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 40
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn epic_tool(title: &str, exe: &str) -> bool {
    let title = title.to_ascii_lowercase();
    let exe = exe.to_ascii_lowercase();
    excluded_executable(&exe)
        || [
            "unrealeditor",
            "ue4editor",
            "ue5editor",
            "launcher",
            "bootstrap",
            "installer",
            "editor-cmd",
            "crashreport",
            "prereq",
            "easyanticheat",
            "battleye",
        ]
        .iter()
        .any(|marker| exe.contains(*marker))
        || [
            "unreal engine",
            "unreal editor",
            "epic games launcher",
            "realitycapture",
            "realityscan",
            "twinmotion",
            "quixel",
            "metahuman",
            "fab plugin",
            "epic online services",
        ]
        .iter()
        .any(|tool| title.starts_with(*tool))
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct EpicItem {
    #[serde(rename = "bIsIncompleteInstall")]
    incomplete: bool,
    #[serde(rename = "bIsApplication")]
    application: Option<bool>,
    #[serde(rename = "bIsExecutable")]
    executable: Option<bool>,
    app_categories: Vec<String>,
    catalog_namespace: String,
    catalog_item_id: String,
    display_name: String,
    install_location: String,
    launch_executable: String,
}

fn parse_epic_manifest(bytes: &[u8]) -> Option<(String, GameInfo)> {
    if bytes.is_empty() || bytes.len() as u64 > MANIFEST_LIMIT {
        return None;
    }
    let item: EpicItem =
        serde_json::from_slice(bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)).ok()?;
    if item.incomplete
        || item.application == Some(false)
        || item.executable == Some(false)
        || !item
            .app_categories
            .iter()
            .any(|category| category.eq_ignore_ascii_case("games"))
        || !valid_epic_id(&item.catalog_namespace)
        || !valid_epic_id(&item.catalog_item_id)
    {
        return None;
    }
    let launch = Path::new(&item.launch_executable);
    let title = item.display_name.trim();
    if title.is_empty()
        || title.chars().count() > 96
        || title.contains(['\\', '/'])
        || title.chars().any(char::is_control)
        || epic_tool(title, launch.file_name()?.to_str()?)
    {
        return None;
    }
    let key = epic_launch_key(Path::new(&item.install_location), launch)?;
    let id = format!(
        "epic:{}:{}",
        item.catalog_namespace.to_ascii_lowercase(),
        item.catalog_item_id.to_ascii_lowercase()
    );
    Some((key, GameInfo::new(id, title)))
}

fn read_epic_manifest_dir(directory: &Path) -> HashMap<String, Option<GameInfo>> {
    let mut games: HashMap<String, Option<GameInfo>> = HashMap::new();
    if ordinary_local_directory(directory).is_none() {
        return games;
    }
    let Ok(meta) = directory.symlink_metadata() else {
        return games;
    };
    if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return games;
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return games;
    };
    let mut remaining = EPIC_SCAN_BYTES;
    for entry in entries.take(EPIC_ENTRY_LIMIT).flatten() {
        if remaining == 0 {
            break;
        }
        let path = entry.path();
        if !path
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|ext| ext.eq_ignore_ascii_case("item"))
        {
            continue;
        }
        let Ok(meta) = path.symlink_metadata() else {
            continue;
        };
        if !meta.is_file()
            || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || meta.len() == 0
            || meta.len() > MANIFEST_LIMIT
            || meta.len() > remaining as u64
        {
            continue;
        }
        let Ok(file) = fs::File::open(path) else {
            continue;
        };
        let mut bytes = Vec::new();
        let result = file
            .take((MANIFEST_LIMIT + 1).min(remaining as u64))
            .read_to_end(&mut bytes);
        remaining = remaining.saturating_sub(bytes.len());
        if result.is_err() || bytes.len() as u64 != meta.len() {
            continue;
        }
        if let Some((key, game)) = parse_epic_manifest(&bytes) {
            // Conflicting records for the same executable are ambiguous. A second
            // identical record is fine; distinct records must not arbitrarily win.
            games
                .entry(key)
                .and_modify(|current| {
                    if current.as_ref() != Some(&game) {
                        *current = None;
                    }
                })
                .or_insert(Some(game));
        }
    }
    games
}

/// Package family name: package-name + underscore + thirteen-character publisher ID.
/// Only ASCII identity strings are accepted; unknown packages are not games.
fn package_family_key(value: &str) -> Option<String> {
    let (name, publisher) = value.rsplit_once('_')?;
    if !(3..=50).contains(&name.len())
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-'))
        || publisher.len() != 13
        || !publisher.bytes().all(|c| c.is_ascii_alphanumeric())
    {
        return None;
    }
    Some(value.to_ascii_lowercase())
}

fn known_package_game(family: &str, exe: &str) -> Option<GameInfo> {
    match (package_family_key(family)?.as_str(), exe) {
        ("microsoft.minecraftuwp_8wekyb3d8bbwe", "minecraft.windows.exe") => {
            Some(GameInfo::new("minecraft-bedrock", "Minecraft"))
        }
        _ => None,
    }
}

fn icon_cache_key(id: &str) -> Option<String> {
    if id == "desktop"
        || id.is_empty()
        || id.len() > 96
        || !id.bytes().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-' | b':')
        })
    {
        return None;
    }
    Some(format!("game-{}", id.replace(':', "+")))
}

fn local_icon_drive(path: &Path) -> Option<()> {
    let key = epic_absolute_key(path)?;
    let root = [key.as_bytes()[0] as u16, b':' as u16, b'\\' as u16, 0];
    // DRIVE_REMOVABLE=2, DRIVE_FIXED=3 (GetDriveTypeW documentation).
    // A mapped network drive can have DOS-drive syntax, so explicitly reject it.
    matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3).then_some(())
}

fn ordinary_local_directory(path: &Path) -> Option<()> {
    local_icon_drive(path)?;
    for component in path.ancestors() {
        let meta = component.symlink_metadata().ok()?;
        if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return None;
        }
        if component.parent().is_none() {
            break;
        }
    }
    Some(())
}

fn valid_cached_icon(path: &Path) -> bool {
    let Some(bytes) = read_local_metadata(path) else {
        return false;
    };
    if bytes.len() as u64 > ICON_FILE_LIMIT || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return false;
    }
    let mut reader =
        image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(ICON_SIZE as u32);
    limits.max_image_height = Some(ICON_SIZE as u32);
    limits.max_alloc = Some(64 * 1024);
    reader.limits(limits);
    reader.decode().ok().is_some_and(|image| {
        image.width() == ICON_SIZE as u32
            && image.height() == ICON_SIZE as u32
            && image.to_rgba8().pixels().any(|pixel| pixel[3] != 0)
    })
}

fn resolve_local_icon(cache: &Path, key: &str, source: &Path) -> Option<PathBuf> {
    use image::{codecs::png::PngEncoder, ImageEncoder};
    // The profile is expected to exist; do not create an arbitrary hierarchy.
    ordinary_local_directory(cache)?;
    let mut dir = cache.to_owned();
    for part in ["game_artwork", "icons"] {
        dir.push(part);
        match fs::create_dir(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return None,
        }
        ordinary_local_directory(&dir)?;
    }
    let path = dir.join(format!("{key}.png"));
    match path.symlink_metadata() {
        Ok(_) => return valid_cached_icon(&path).then_some(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    let rgba = extract_exe_icon(source)?;
    let mut bytes = Vec::new();
    PngEncoder::new(&mut bytes)
        .write_image(
            &rgba,
            ICON_SIZE as u32,
            ICON_SIZE as u32,
            image::ExtendedColorType::Rgba8,
        )
        .ok()?;
    if bytes.is_empty() || bytes.len() as u64 > ICON_FILE_LIMIT {
        return None;
    }
    // Never overwrite an unknown existing file or link, including on a racing cache fill.
    let mut tmp = tempfile::NamedTempFile::new_in(&dir).ok()?;
    tmp.write_all(&bytes).ok()?;
    tmp.as_file_mut().sync_all().ok()?;
    if tmp.persist_noclobber(&path).is_err() && !valid_cached_icon(&path) {
        return None;
    }
    valid_cached_icon(&path).then_some(path)
}

struct OwnedIcon(HICON);
impl Drop for OwnedIcon {
    fn drop(&mut self) {
        unsafe {
            DestroyIcon(self.0);
        }
    }
}
struct MemoryDc(HDC);
impl Drop for MemoryDc {
    fn drop(&mut self) {
        unsafe {
            DeleteDC(self.0);
        }
    }
}
struct Dib(HBITMAP);
impl Drop for Dib {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.0);
        }
    }
}
struct SelectedBitmap {
    dc: HDC,
    old: HGDIOBJ,
}
impl Drop for SelectedBitmap {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
        }
    }
}

/// The Shell resource extractor returns just the executable's embedded icon,
/// not a generic association fallback. It does not launch the executable.
/// No COM shell extension, window messaging, or process memory is used here.
fn extract_exe_icon(source: &Path) -> Option<Vec<u8>> {
    if !source
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("exe"))
    {
        return None;
    }
    ordinary_local_directory(source.parent()?)?;
    let meta = source.symlink_metadata().ok()?;
    if !meta.is_file()
        || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || meta.len() == 0
    {
        return None;
    }
    let wide: Vec<u16> = source.as_os_str().encode_wide().chain([0]).collect();
    if wide.len() > 32768 || wide[..wide.len() - 1].contains(&0) {
        return None;
    }
    let mut icon = std::ptr::null_mut();
    let n = unsafe { ExtractIconExW(wide.as_ptr(), 0, &mut icon, std::ptr::null_mut(), 1) };
    if icon.is_null() {
        return None;
    }
    let icon = OwnedIcon(icon);
    if n != 1 {
        return None;
    }
    let black = draw_icon_background(icon.0, 0)?;
    let white = draw_icon_background(icon.0, 255)?;
    icon_rgba(&black, &white)
}

/// Draw to a bounded 32-bit top-down DIB selected into a private memory DC.
/// Explicit flush precedes any CPU read; handles are always released in order.
fn draw_icon_background(icon: HICON, background: u8) -> Option<Vec<u8>> {
    let dc = unsafe { CreateCompatibleDC(std::ptr::null_mut()) };
    if dc.is_null() {
        return None;
    }
    let dc = MemoryDc(dc);
    let mut info: BITMAPINFO = unsafe { std::mem::zeroed() };
    info.bmiHeader = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: ICON_SIZE as i32,
        biHeight: -(ICON_SIZE as i32),
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        biSizeImage: ICON_BYTES as u32,
        biXPelsPerMeter: 0,
        biYPelsPerMeter: 0,
        biClrUsed: 0,
        biClrImportant: 0,
    };
    let mut bits = std::ptr::null_mut();
    let bitmap = unsafe {
        CreateDIBSection(
            dc.0,
            &info,
            DIB_RGB_COLORS,
            &mut bits,
            std::ptr::null_mut(),
            0,
        )
    };
    if bitmap.is_null() {
        return None;
    }
    let bitmap = Dib(bitmap);
    if bits.is_null() {
        return None;
    }
    let old = unsafe { SelectObject(dc.0, bitmap.0) };
    if old.is_null() || old as isize == -1 {
        return None;
    }
    let _selected = SelectedBitmap { dc: dc.0, old };
    if unsafe { GdiFlush() } == 0 {
        return None;
    }
    // The DIB dimensions/format above are constant; no external pointer length
    // is trusted. Four bytes per pixel, no row padding at 32 bits/pixel.
    unsafe {
        let pixels = std::slice::from_raw_parts_mut(bits.cast::<u8>(), ICON_BYTES);
        for pixel in pixels.chunks_exact_mut(4) {
            pixel.copy_from_slice(&[background, background, background, 255]);
        }
    }
    if unsafe {
        DrawIconEx(
            dc.0,
            0,
            0,
            icon,
            ICON_SIZE as i32,
            ICON_SIZE as i32,
            0,
            std::ptr::null_mut(),
            DI_NORMAL,
        )
    } == 0
        || unsafe { GdiFlush() } == 0
    {
        return None;
    }
    Some(unsafe { std::slice::from_raw_parts(bits.cast::<u8>(), ICON_BYTES) }.to_vec())
}

/// Recover ordinary straight-alpha RGBA from black and white composites,
/// including old mask icons where GDI does not provide usable destination alpha.
fn icon_rgba(black: &[u8], white: &[u8]) -> Option<Vec<u8>> {
    if black.len() != ICON_BYTES || white.len() != ICON_BYTES {
        return None;
    }
    let mut out = Vec::with_capacity(ICON_BYTES);
    let mut nonempty = false;
    for (dark, light) in black.chunks_exact(4).zip(white.chunks_exact(4)) {
        let transparency = (u16::from(light[0].saturating_sub(dark[0]))
            + u16::from(light[1].saturating_sub(dark[1]))
            + u16::from(light[2].saturating_sub(dark[2]))
            + 1)
            / 3;
        let alpha = (255 - transparency) as u8;
        if alpha == 0 {
            out.extend([0, 0, 0, 0]);
            continue;
        }
        nonempty = true;
        for channel in [2, 1, 0] {
            // Legacy XOR-invert pixels cannot be represented faithfully on a
            // transparent background; the black composite is the best effort.
            let color = ((u32::from(dark[channel]) * 255 + u32::from(alpha) / 2) / u32::from(alpha))
                .min(255) as u8;
            out.push(color);
        }
        out.push(alpha);
    }
    nonempty.then_some(out)
}

fn literal_game_title(value: &str) -> Option<&str> {
    let title = value.trim();
    (!title.is_empty()
        && title.chars().count() <= 96
        && !title.contains(['\\', '/'])
        && !title.chars().any(|c| {
            c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        && !title.to_ascii_lowercase().starts_with("ms-resource:"))
    .then_some(title)
}

/// Avoid network paths and reparse points for all optional local detection inputs.
/// A bounded read never executes, follows metadata paths, or changes access rights.
fn read_local_metadata(path: &Path) -> Option<Vec<u8>> {
    local_icon_drive(path)?;
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file()
        || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || meta.len() == 0
        || meta.len() > MANIFEST_LIMIT
    {
        return None;
    }
    for ancestor in path
        .parent()?
        .ancestors()
        .take_while(|ancestor| ancestor.parent().is_some())
    {
        let meta = ancestor.symlink_metadata().ok()?;
        if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return None;
        }
    }
    let mut bytes = Vec::new();
    let file = fs::File::open(path).ok()?;
    file.take(MANIFEST_LIMIT + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 == meta.len()).then_some(bytes)
}

/// User-owned optional file, read from the same local data profile as clip
/// metadata. Exact paths or package family names only, never regexes/globs or
/// basename/prefix matching. No executable paths enter clip/UI data.
#[derive(Default)]
struct CustomCache {
    checked: Option<Instant>,
    revision: u64,
    entries: CustomEntries,
}
#[derive(Default)]
struct CustomEntries {
    paths: HashMap<String, Option<GameInfo>>,
    packages: HashMap<String, Option<GameInfo>>,
}
#[derive(Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
struct CustomFile {
    games: Vec<CustomEntry>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CustomEntry {
    path: Option<String>,
    package_family: Option<String>,
    id: String,
    title: String,
}
const MANUAL_MAPPING_FILE: &str = "game-mappings.json";
static MANUAL_MAPPING_REVISION: AtomicU64 = AtomicU64::new(0);
static MANUAL_MAPPING_WRITE: Mutex<()> = Mutex::new(());

fn valid_custom_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_'))
}

fn manual_executable_key(path: &Path) -> Option<String> {
    path.extension()?
        .to_str()?
        .eq_ignore_ascii_case("exe")
        .then_some(())?;
    local_icon_drive(path)?;
    epic_absolute_key(path)
}

/// Verify a local PE executable header, without launching or loading the file.
/// Read at most the DOS header, PE/COFF header and optional-header magic.
fn valid_manual_executable(path: &Path) -> Option<()> {
    manual_executable_key(path)?;
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    if excluded_executable(&name) {
        return None;
    }
    ordinary_local_directory(path.parent()?)?;
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return None;
    }
    let mut file = fs::File::open(path).ok()?;
    let mut dos = [0u8; 64];
    file.read_exact(&mut dos).ok()?;
    if &dos[..2] != b"MZ" {
        return None;
    }
    let pe_offset = u32::from_le_bytes(dos[60..64].try_into().ok()?) as u64;
    if !(64..=1024 * 1024).contains(&pe_offset) || pe_offset + 26 > meta.len() {
        return None;
    }
    file.seek(SeekFrom::Start(pe_offset)).ok()?;
    let mut pe = [0u8; 26];
    file.read_exact(&mut pe).ok()?;
    if &pe[..4] != b"PE\0\0" {
        return None;
    }
    let machine = u16::from_le_bytes(pe[4..6].try_into().ok()?);
    let sections = u16::from_le_bytes(pe[6..8].try_into().ok()?);
    let optional_size = u16::from_le_bytes(pe[20..22].try_into().ok()?);
    let characteristics = u16::from_le_bytes(pe[22..24].try_into().ok()?);
    let magic = u16::from_le_bytes(pe[24..26].try_into().ok()?);
    (machine != 0
        && (1..=96).contains(&sections)
        && optional_size >= (if magic == 0x20b { 112 } else { 96 })
        && pe_offset + 24 + optional_size as u64 + 40 * sections as u64 <= meta.len()
        && characteristics & 0x0002 != 0
        && characteristics & 0x2000 == 0
        && matches!(magic, 0x10b | 0x20b))
    .then_some(())
}

fn mapping_matches(entry: &CustomEntry, key: &str) -> bool {
    entry.package_family.is_none()
        && entry
            .path
            .as_deref()
            .and_then(|path| epic_absolute_key(Path::new(path)))
            .is_some_and(|path| path == key)
}

fn load_manual_file(cache_root: &Path) -> anyhow::Result<(PathBuf, CustomFile)> {
    anyhow::ensure!(
        ordinary_local_directory(cache_root).is_some(),
        "The local game mapping folder is unavailable or unsafe."
    );
    let path = cache_root.join(MANUAL_MAPPING_FILE);
    let file = match path.symlink_metadata() {
        Ok(_) => {
            let bytes = read_local_metadata(&path).ok_or_else(|| {
                anyhow::anyhow!(
                    "Existing game mappings are unavailable or invalid; nothing changed."
                )
            })?;
            let parsed: CustomFile =
                serde_json::from_slice(bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes))
                    .map_err(|_| {
                    anyhow::anyhow!("Existing game mappings are malformed; nothing changed.")
                })?;
            anyhow::ensure!(
                parsed.games.len() <= LOCAL_MAPPING_LIMIT,
                "Existing game mappings exceed their limit; nothing changed."
            );
            parsed
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => CustomFile::default(),
        Err(_) => anyhow::bail!("Existing game mappings are unavailable; nothing changed."),
    };
    Ok((path, file))
}

fn save_manual_file(path: &Path, file: &CustomFile) -> anyhow::Result<()> {
    anyhow::ensure!(
        file.games.len() <= LOCAL_MAPPING_LIMIT,
        "Game mapping limit reached."
    );
    let bytes = serde_json::to_vec_pretty(file)
        .map_err(|_| anyhow::anyhow!("Game mapping could not be encoded."))?;
    anyhow::ensure!(
        bytes.len() as u64 <= MANIFEST_LIMIT,
        "Game mapping file is too large."
    );
    crate::config::atomic_write(path, &bytes)
        .map_err(|_| anyhow::anyhow!("Game mapping could not be saved; try again."))?;
    MANUAL_MAPPING_REVISION.fetch_add(1, Ordering::Release);
    Ok(())
}

/// Register an explicitly selected local game executable or replace its title.
/// Only the sanitized custom ID/title return to the UI/clip metadata.
/// The executable path is stored exclusively in the private local mapping file.
pub(crate) fn register_manual_game(
    cache_root: &Path,
    executable: &Path,
    title: &str,
) -> anyhow::Result<GameInfo> {
    let title = literal_game_title(title).ok_or_else(|| {
        anyhow::anyhow!(
            "Enter a game name of up to 96 characters, without paths or control characters."
        )
    })?;
    let key = manual_executable_key(executable)
        .ok_or_else(|| anyhow::anyhow!("Choose a local Windows game executable (.exe)."))?;
    anyhow::ensure!(
        valid_manual_executable(executable).is_some(),
        "Choose a regular game executable, not a launcher, shortcut, DLL or invalid file."
    );
    let _lock = MANUAL_MAPPING_WRITE
        .lock()
        .map_err(|_| anyhow::anyhow!("Game mapping is busy; try again."))?;
    let (path, mut file) = load_manual_file(cache_root)?;
    let mut matching = file
        .games
        .iter()
        .filter(|entry| mapping_matches(entry, &key));
    let id = if let Some(first) = matching.next() {
        anyhow::ensure!(
            valid_custom_id(&first.id) && matching.all(|entry| entry.id == first.id),
            "Conflicting mappings exist for this game; remove them before adding it again."
        );
        first.id.clone()
    } else {
        uuid::Uuid::new_v4().simple().to_string()
    };
    anyhow::ensure!(!file.games.iter().any(|entry| {
        !mapping_matches(entry, &key) && entry.id == id && entry.title != title
    }), "This game's ID belongs to other executable mappings; remove this mapping before renaming it.");
    file.games.retain(|entry| !mapping_matches(entry, &key));
    file.games.push(CustomEntry {
        path: Some(key),
        package_family: None,
        id: id.clone(),
        title: title.into(),
    });
    save_manual_file(&path, &file)?;
    Ok(GameInfo::new(format!("custom:{id}"), title))
}

/// Remove only the explicitly selected executable's local mapping.
/// Clips, artwork, package mappings and every unrelated entry are preserved.
pub(crate) fn remove_manual_game(cache_root: &Path, executable: &Path) -> anyhow::Result<()> {
    let key = manual_executable_key(executable)
        .ok_or_else(|| anyhow::anyhow!("Choose a local Windows game executable (.exe)."))?;
    let _lock = MANUAL_MAPPING_WRITE
        .lock()
        .map_err(|_| anyhow::anyhow!("Game mapping is busy; try again."))?;
    let (path, mut file) = load_manual_file(cache_root)?;
    let before = file.games.len();
    file.games.retain(|entry| !mapping_matches(entry, &key));
    anyhow::ensure!(
        file.games.len() != before,
        "No manual mapping exists for this game."
    );
    save_manual_file(&path, &file)
}

fn insert_unambiguous(map: &mut HashMap<String, Option<GameInfo>>, key: String, game: GameInfo) {
    map.entry(key)
        .and_modify(|current| {
            if current.as_ref() != Some(&game) {
                *current = None;
            }
        })
        .or_insert(Some(game));
}
impl CustomEntries {
    fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.is_empty() || bytes.len() as u64 > MANIFEST_LIMIT {
            return None;
        }
        let file: CustomFile =
            serde_json::from_slice(bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes))
                .ok()?;
        if file.games.len() > LOCAL_MAPPING_LIMIT {
            return None;
        }
        let mut entries = Self::default();
        for entry in file.games {
            let id = entry.id.as_str();
            if !valid_custom_id(id) {
                continue;
            }
            let Some(title) = literal_game_title(&entry.title) else {
                continue;
            };
            let game = GameInfo::new(format!("custom:{id}"), title);
            match (entry.path, entry.package_family) {
                (Some(path), None) => {
                    let path = Path::new(&path);
                    if path
                        .extension()
                        .and_then(OsStr::to_str)
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
                    {
                        if let Some(key) = epic_absolute_key(path) {
                            insert_unambiguous(&mut entries.paths, key, game);
                        }
                    }
                }
                (None, Some(family)) => {
                    if let Some(key) = package_family_key(&family) {
                        insert_unambiguous(&mut entries.packages, key, game);
                    }
                }
                _ => {}
            }
        }
        Some(entries)
    }
    fn lookup(&self, image: &Path, family: Option<&str>) -> Option<GameInfo> {
        // If a path is present but its records conflict, do not let an uncertain
        // package fallback silently pick a different custom label.
        if let Some(path) = epic_absolute_key(image).and_then(|path| self.paths.get(&path)) {
            return path.clone();
        }
        family
            .and_then(package_family_key)
            .and_then(|key| self.packages.get(&key))
            .cloned()
            .flatten()
    }
}
impl CustomCache {
    fn classify(&mut self, image: &Path, family: Option<&str>, now: Instant) -> Option<GameInfo> {
        let revision = MANUAL_MAPPING_REVISION.load(Ordering::Acquire);
        if self.revision != revision
            || self
                .checked
                .is_none_or(|t| now.duration_since(t) >= CACHE_TTL)
        {
            self.revision = revision;
            self.entries = crate::config::Paths::discover()
                .ok()
                .and_then(|paths| read_local_metadata(&paths.local.join(MANUAL_MAPPING_FILE)))
                .and_then(|bytes| CustomEntries::parse(&bytes))
                .unwrap_or_default();
            self.checked = Some(now);
        }
        self.entries.lookup(image, family)
    }
}

/// Microsoft GDK installs titles with a MicrosoftGame.config file. Only a fixed
/// filename directly above the current executable is inspected, at most six
/// ancestors. No directory enumeration or WindowsApps ownership changes.
fn read_gdk_manifest(image: &Path) -> Option<GameInfo> {
    epic_absolute_key(image)?;
    let mut result = None;
    for root in image.parent()?.ancestors().take(GDK_ANCESTOR_LIMIT) {
        let file = root.join("MicrosoftGame.config");
        if let Some(data) = read_local_metadata(&file) {
            if let Some(game) = parse_gdk_manifest(&data, root, image) {
                if result.as_ref().is_some_and(|previous| previous != &game) {
                    return None;
                }
                result = Some(game);
            }
        }
    }
    result
}

/// A small, strict subset of the documented GDK XML schema. The document must
/// be valid UTF-8 XML, contain one Game/Identity, ShellVisuals and ExecutableList,
/// and list this exact PC executable via a safe relative path. XML entities /
/// DTD, Store resource resolution, file traversal and launch arguments are not used.
fn parse_gdk_manifest(bytes: &[u8], root: &Path, image: &Path) -> Option<GameInfo> {
    use xml::{
        attribute::OwnedAttribute,
        reader::{EventReader, XmlEvent},
    };
    fn attr<'a>(attributes: &'a [OwnedAttribute], name: &str) -> Option<&'a str> {
        attributes
            .iter()
            .find(|a| {
                a.name.local_name == name && a.name.namespace.is_none() && a.name.prefix.is_none()
            })
            .map(|a| a.value.as_str())
    }
    if bytes.is_empty() || bytes.len() as u64 > MANIFEST_LIMIT {
        return None;
    }
    let source = std::str::from_utf8(bytes)
        .ok()?
        .trim_start_matches('\u{feff}');
    if source.contains("<!DOCTYPE") || source.contains("<!ENTITY") {
        return None;
    }
    let foreground = epic_absolute_key(image)?;
    let mut stack: Vec<String> = Vec::new();
    let mut identity = None;
    let mut visual = None;
    let mut executable_list = false;
    let mut executable = None; // Some(None) means exact match with no name override.
    let mut finished = false;
    for (count, event) in EventReader::new(source.as_bytes()).into_iter().enumerate() {
        if count >= 4096 {
            return None;
        }
        match event.ok()? {
            XmlEvent::StartElement {
                name, attributes, ..
            } => {
                if stack.len() >= 32 {
                    return None;
                }
                // Ignore unrelated namespaced extension elements; never treat one
                // as a required unqualified GDK schema node.
                let tag = if name.namespace.is_none() && name.prefix.is_none() {
                    name.local_name
                } else {
                    String::new()
                };
                match (stack.as_slice(), tag.as_str()) {
                    ([], "Game") => {
                        if !matches!(attr(&attributes, "configVersion"), Some("0" | "1")) {
                            return None;
                        }
                    }
                    ([], _) => return None,
                    ([game], "Identity") if game == "Game" => {
                        if identity.is_some() {
                            return None;
                        }
                        let name = attr(&attributes, "Name")?;
                        let publisher = attr(&attributes, "Publisher")?.trim();
                        if !(3..=50).contains(&name.len())
                            || !name
                                .bytes()
                                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-'))
                            || publisher.is_empty()
                        {
                            return None;
                        }
                        // Package name is version-independent; never persist publisher DN.
                        identity = Some(name.to_ascii_lowercase().replace('.', "_"));
                    }
                    ([game], "ShellVisuals") if game == "Game" => {
                        if visual.is_some() {
                            return None;
                        }
                        visual = Some(
                            literal_game_title(attr(&attributes, "DefaultDisplayName")?)?
                                .to_owned(),
                        );
                    }
                    ([game], "ExecutableList") if game == "Game" => {
                        if executable_list {
                            return None;
                        }
                        executable_list = true;
                    }
                    ([game, list], "Executable") if game == "Game" && list == "ExecutableList" => {
                        let Some(name) = attr(&attributes, "Name") else {
                            return None;
                        };
                        let path = Path::new(name);
                        if epic_launch_key(root, path).as_deref() == Some(foreground.as_str()) {
                            if executable.is_some()
                                || !matches!(
                                    attr(&attributes, "TargetDeviceFamily"),
                                    None | Some("PC")
                                )
                                || !matches!(attr(&attributes, "IsDevOnly"), None | Some("false"))
                            {
                                return None;
                            }
                            let title = match attr(&attributes, "OverrideDisplayName") {
                                Some(title) if !title.trim().is_empty() => {
                                    Some(literal_game_title(title)?.to_owned())
                                }
                                _ => None,
                            };
                            executable = Some(title);
                        }
                    }
                    _ => {}
                }
                stack.push(tag);
            }
            XmlEvent::EndElement { .. } => {
                stack.pop()?;
            }
            XmlEvent::EndDocument => {
                finished = true;
                break;
            }
            _ => {}
        }
    }
    if !finished || !stack.is_empty() || !executable_list {
        return None;
    }
    let identity = identity?;
    let visual = visual?;
    let title = executable?.unwrap_or(visual);
    if epic_tool(&title, image.file_name()?.to_str()?) {
        return None;
    }
    Some(GameInfo::new(format!("gdk:{identity}"), title))
}

fn valid_steam_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 10
        && id.bytes().all(|c| c.is_ascii_digit())
        && id
            .parse::<u32>()
            .is_ok_and(|n| n > 0 && n.to_string() == id)
}

/// Valve manifest tokenizer only reads the AppState key/value pairs at depth 1.
/// It accepts quoted strings and braces but rejects malformed or huge inputs.
fn parse_manifest(source: &str, filename_id: &str, directory: &str) -> Option<GameInfo> {
    let mut tokens = Vdf(source.trim_start_matches('\u{feff}').chars().peekable());
    if tokens.token()? != Some(Token::Text("AppState".to_owned()))
        || tokens.token()? != Some(Token::Open)
    {
        return None;
    }
    let mut depth = 1u32;
    let mut id = None;
    let mut title = None;
    let mut install = None;
    let mut key: Option<String> = None;
    while let Some(t) = tokens.token()? {
        match t {
            Token::Open => {
                depth = depth.checked_add(1)?;
                key = None;
                if depth > 64 {
                    return None;
                }
            }
            Token::Close => {
                depth = depth.checked_sub(1)?;
                key = None;
                if depth == 0 {
                    break;
                }
            }
            Token::Text(value) if depth == 1 => {
                if let Some(k) = key.take() {
                    match k.as_str() {
                        "appid" => id = Some(value),
                        "name" => title = Some(value),
                        "installdir" => install = Some(value),
                        _ => {}
                    }
                } else {
                    key = Some(value.to_ascii_lowercase());
                }
            }
            Token::Text(_) => {}
        }
    }
    if depth != 0
        || id.as_deref() != Some(filename_id)
        || !valid_steam_id(filename_id)
        || !install?.eq_ignore_ascii_case(directory)
    {
        return None;
    }
    let title: String = title?
        .chars()
        .filter(|c| !c.is_control())
        .take(96)
        .collect();
    let title = title.trim();
    if title.is_empty() || title.contains('\\') || title.contains('/') {
        // Avoid exposing a malformed value that is a path.
        return None;
    }
    Some(GameInfo::new(format!("steam:{filename_id}"), title))
}

#[derive(PartialEq, Eq)]
enum Token {
    Text(String),
    Open,
    Close,
}
struct Vdf<'a>(std::iter::Peekable<std::str::Chars<'a>>);
impl Vdf<'_> {
    fn token(&mut self) -> Option<Option<Token>> {
        let c = loop {
            let Some(c) = self.0.next() else {
                return Some(None);
            };
            if c.is_whitespace() {
                continue;
            }
            if c == '/' && self.0.peek() == Some(&'/') {
                self.0.next();
                for c in self.0.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
                continue;
            }
            break c;
        };
        match c {
            '{' => Some(Some(Token::Open)),
            '}' => Some(Some(Token::Close)),
            '"' => {
                let mut value = String::new();
                loop {
                    let c = self.0.next()?;
                    match c {
                        '"' => break,
                        '\\' => match self.0.next()? {
                            '\\' => value.push('\\'),
                            '"' => value.push('"'),
                            other => {
                                value.push('\\');
                                value.push(other);
                            }
                        },
                        other => value.push(other),
                    }
                    if value.len() > 4096 {
                        return None;
                    }
                }
                Some(Some(Token::Text(value)))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn known_games_exclude_launchers() {
        assert_eq!(
            known_game("robloxplayerbeta.exe").map(|g| g.title),
            Some("Roblox".into())
        );
        assert!(known_game("robloxstudiobeta.exe").is_none());
        assert!(excluded_executable("steamwebhelper.exe"));
        assert!(excluded_executable("crashreportclient.exe"));
        assert!(known_game("unknown.exe").is_none());
    }
    #[test]
    fn steam_path_must_have_exact_common_parent() {
        let path = Path::new(r"D:\SteamLibrary\steamapps\common\Example\Bin\play.exe");
        let (steamapps, root) = steam_install_dir(path).expect("steam installation");
        assert_eq!(steamapps.file_name(), Some(OsStr::new("steamapps")));
        assert_eq!(root.file_name(), Some(OsStr::new("Example")));
        assert!(steam_install_dir(Path::new(r"D:\common\Example\play.exe")).is_none());
    }
    #[test]
    fn manifest_id_directory_and_top_level_values_are_checked() {
        let manifest = r#""AppState" {
            "appid" "1234"
            "name" "Some Game"
            "installdir" "Example"
            "InstalledDepots" { "name" "Wrong Name" "appid" "5555" }
        }"#;
        let result = parse_manifest(manifest, "1234", "example").expect("valid manifest");
        assert_eq!(result.id, "steam:1234");
        assert_eq!(result.title, "Some Game");
        assert!(parse_manifest(manifest, "5555", "Example").is_none());
        assert!(parse_manifest(manifest, "1234", "NotExample").is_none());
        assert!(parse_manifest(&manifest[..manifest.len() - 1], "1234", "Example").is_none());
    }
    fn epic_fixture() -> serde_json::Value {
        serde_json::json!({
            "bIsIncompleteInstall": false,
            "bIsApplication": true,
            "bIsExecutable": true,
            "AppCategories": ["public", "games"],
            "CatalogNamespace": "ExampleNS",
            "CatalogItemId": "Example123",
            "DisplayName": "Example Game",
            "InstallLocation": r"D:\EpicGames\Example",
            "LaunchExecutable": r"Binaries/Win64/Example-Win64-Shipping.exe"
        })
    }
    fn parse_epic_fixture(item: &serde_json::Value) -> Option<(String, GameInfo)> {
        parse_epic_manifest(&serde_json::to_vec(item).unwrap())
    }
    #[test]
    fn epic_manifest_matches_exact_executable_and_sanitizes_id() {
        let (key, game) = parse_epic_fixture(&epic_fixture()).expect("complete game manifest");
        assert_eq!(game.id, "epic:examplens:example123");
        assert_eq!(game.title, "Example Game");
        assert_eq!(
            epic_absolute_key(Path::new(
                r"d:\EPICGAMES\example\binaries\win64\example-win64-shipping.EXE"
            ))
            .as_deref(),
            Some(key.as_str())
        );
        assert_ne!(
            epic_absolute_key(Path::new(r"D:\EpicGames\Example\Binaries\Win64\helper.exe"))
                .as_deref(),
            Some(key.as_str())
        );
        assert_ne!(
            epic_absolute_key(Path::new(
                r"D:\EpicGames\Example2\Binaries\Win64\Example-Win64-Shipping.exe"
            ))
            .as_deref(),
            Some(key.as_str())
        );
    }
    #[test]
    fn epic_manifest_rejects_tools_incomplete_and_untrusted_paths() {
        for (field, value) in [
            ("bIsIncompleteInstall", serde_json::json!(true)),
            ("bIsExecutable", serde_json::json!(false)),
            ("bIsApplication", serde_json::json!(false)),
            ("AppCategories", serde_json::json!(["applications"])),
            ("DisplayName", serde_json::json!("Unreal Engine 5")),
            (
                "LaunchExecutable",
                serde_json::json!("EpicGamesLauncher.exe"),
            ),
            (
                "LaunchExecutable",
                serde_json::json!(r"Binaries\UnrealEditor.exe"),
            ),
            ("LaunchExecutable", serde_json::json!(r"..\Other.exe")),
            (
                "LaunchExecutable",
                serde_json::json!(r"C:\Windows\notepad.exe"),
            ),
            ("InstallLocation", serde_json::json!(r"D:relative")),
            (
                "InstallLocation",
                serde_json::json!(r"\\server\share\Example"),
            ),
            ("InstallLocation", serde_json::json!(r"D:\")),
            ("CatalogItemId", serde_json::json!(r"..\not-an-id")),
            ("CatalogNamespace", serde_json::json!("bad:id")),
        ] {
            let mut item = epic_fixture();
            item[field] = value;
            assert!(
                parse_epic_fixture(&item).is_none(),
                "accepted invalid {field}"
            );
        }
        let mut unknown = epic_fixture();
        unknown.as_object_mut().unwrap().remove("AppCategories");
        assert!(parse_epic_fixture(&unknown).is_none());
        assert!(parse_epic_manifest(&vec![b' '; MANIFEST_LIMIT as usize + 1]).is_none());
    }
    #[test]
    fn epic_manifest_directory_rejects_conflicting_exact_executable_records() {
        let dir = tempfile::tempdir().unwrap();
        let item = epic_fixture();
        let (key, game) = parse_epic_fixture(&item).unwrap();
        fs::write(
            dir.path().join("one.item"),
            serde_json::to_vec(&item).unwrap(),
        )
        .unwrap();
        fs::write(dir.path().join("ignored.json"), b"not an item").unwrap();
        assert_eq!(
            read_epic_manifest_dir(dir.path()).get(&key),
            Some(&Some(game))
        );
        let mut duplicate = item;
        duplicate["CatalogItemId"] = serde_json::json!("Different");
        fs::write(
            dir.path().join("two.item"),
            serde_json::to_vec(&duplicate).unwrap(),
        )
        .unwrap();
        assert_eq!(read_epic_manifest_dir(dir.path()).get(&key), Some(&None));
    }
    #[test]
    fn icon_cache_names_do_not_allow_paths_or_desktop() {
        assert_eq!(
            icon_cache_key("steam:730").as_deref(),
            Some("game-steam+730")
        );
        assert_eq!(
            icon_cache_key("custom:my_game").as_deref(),
            Some("game-custom+my_game")
        );
        for id in [
            "desktop",
            "",
            "..",
            "../secret",
            r"..\secret",
            "custom:bad+collision",
            "C:\\private",
        ] {
            assert!(icon_cache_key(id).is_none());
        }
        assert!(Detector::default()
            .icon_for_current(Path::new(r"C:\invalid"))
            .is_none());
    }

    #[test]
    fn icon_alpha_recovers_opaque_transparent_and_partial_pixels() {
        let mut black = vec![0; ICON_BYTES];
        let mut white = vec![255; ICON_BYTES];
        assert!(icon_rgba(&black, &white).is_none());
        black[..4].copy_from_slice(&[0, 0, 255, 255]);
        white[..4].copy_from_slice(&[0, 0, 255, 255]);
        black[8..12].copy_from_slice(&[0, 128, 0, 255]);
        white[8..12].copy_from_slice(&[127, 255, 127, 255]);
        let rgba = icon_rgba(&black, &white).unwrap();
        assert_eq!(&rgba[..4], &[255, 0, 0, 255]);
        assert_eq!(&rgba[4..8], &[0, 0, 0, 0]);
        assert_eq!(&rgba[8..12], &[0, 255, 0, 128]);
        assert!(icon_rgba(&black[..4], &white).is_none());
    }

    #[test]
    fn native_local_icon_cache_uses_project_executable_resource_only() {
        // build.rs embeds project icon resources in Windows test binaries. Do
        // not inspect private/random executables or launch an app in this test.
        let dir = tempfile::tempdir().unwrap();
        let source = std::env::current_exe().unwrap();
        let key = icon_cache_key("custom:icon-fixture").unwrap();
        let path = resolve_local_icon(dir.path(), &key, &source)
            .expect("test executable has embedded icon resource");
        assert!(valid_cached_icon(&path));
        assert_eq!(
            path,
            dir.path()
                .join("game_artwork")
                .join("icons")
                .join("game-custom+icon-fixture.png")
        );
        // A missing executable cannot be extracted, but the valid disk cache
        // is usable without reopening or even looking up the original source.
        let missing = dir.path().join("does-not-exist.exe");
        assert_eq!(resolve_local_icon(dir.path(), &key, &missing), Some(path));
        let invalid = dir
            .path()
            .join("game_artwork")
            .join("icons")
            .join("game-invalid.png");
        fs::write(&invalid, b"unrecognized existing file").unwrap();
        assert!(resolve_local_icon(dir.path(), "game-invalid", &source).is_none());
        assert_eq!(fs::read(invalid).unwrap(), b"unrecognized existing file");
    }

    #[test]
    fn additional_publishers_recognize_game_exes_not_client_or_helpers() {
        let examples = [
            ("fc26.exe", "EA Sports FC 26"),
            ("bf2042.exe", "Battlefield 2042"),
            ("rainbowsix.exe", "Rainbow Six Siege"),
            ("acvalhalla.exe", "Assassin's Creed Valhalla"),
            ("diablo iv.exe", "Diablo IV"),
            ("wowclassic.exe", "World of Warcraft Classic"),
            ("forzahorizon5.exe", "Forza Horizon 5"),
            ("haloinfinite.exe", "Halo Infinite"),
            ("eldenring.exe", "ELDEN RING"),
        ];
        for (exe, title) in examples {
            assert_eq!(known_game(exe).unwrap().title, title);
        }
        for exe in [
            "gamingapp.exe",
            "gamelaunchhelper.exe",
            "applicationframehost.exe",
            "ubisoftgamelauncher64.exe",
            "eadesktop.exe",
            "battle.net.exe",
            "custom-launcher.exe",
            "easyanticheat_eos.exe",
        ] {
            assert!(excluded_executable(exe), "{exe}");
            assert!(known_game(exe).is_none());
        }
        for exe in ["game.exe", "javaw.exe", "cod.exe"] {
            assert!(known_game(exe).is_none());
        }
    }

    #[test]
    fn native_package_identity_is_exact_and_unknown_packages_not_games() {
        assert_eq!(
            package_family_key("Microsoft.MinecraftUWP_8WEKYB3D8BBWE").as_deref(),
            Some("microsoft.minecraftuwp_8wekyb3d8bbwe")
        );
        assert_eq!(
            known_package_game(
                "Microsoft.MinecraftUWP_8wekyb3d8bbwe",
                "minecraft.windows.exe"
            )
            .unwrap()
            .id,
            "minecraft-bedrock"
        );
        assert!(
            known_package_game("Microsoft.MinecraftUWP_8wekyb3d8bbwe", "some-helper.exe").is_none()
        );
        assert!(known_package_game(
            "Microsoft.WindowsCalculator_8wekyb3d8bbwe",
            "calculator.exe"
        )
        .is_none());
        for invalid in [
            "NoPublisher",
            "Example_abc",
            "Example/Name_8wekyb3d8bbwe",
            "Example_Name_8wekyb3d8bbwe",
            "Example_8wekyb3d8bbw!",
        ] {
            assert!(package_family_key(invalid).is_none());
        }
    }

    #[test]
    fn custom_mappings_are_explicit_exact_and_stable() {
        let bytes = serde_json::to_vec(&serde_json::json!({"games":[
            {"id":"local-game","title":"Local Game","path":r"D:\Games\Local\Game.exe"},
            {"id":"store-game","title":"Store Game","package_family":"Publisher.Sample_8wekyb3d8bbwe"},
            {"id":"bad-slug!","title":"Unexpected","path":r"D:\Games\Other.exe"},
            {"id":"relative","title":"Unexpected","path":r"relative\Game.exe"},
            {"id":"traverse","title":"Unexpected","path":r"D:\Games\..\Game.exe"},
            {"id":"network","title":"Unexpected","path":r"\\server\share\Game.exe"},
            {"id":"both","title":"Unexpected","path":r"D:\Games\Both.exe","package_family":"Publisher.Both_8wekyb3d8bbwe"},
            {"id":"resource","title":"ms-resource:name","path":r"D:\Games\Resource.exe"},
            {"id":"duplicate-one","title":"First","path":r"D:\Games\Duplicate.exe"},
            {"id":"duplicate-two","title":"Second","path":r"d:\games\duplicate.exe"}
        ]})).unwrap();
        let entries = CustomEntries::parse(&bytes).unwrap();
        let game = entries
            .lookup(Path::new(r"d:\games\local\GAME.exe"), None)
            .unwrap();
        assert_eq!(game.id, "custom:local-game");
        assert_eq!(game.title, "Local Game");
        assert_eq!(game.art_key, "custom:local-game");
        assert!(entries
            .lookup(Path::new(r"D:\Games\Other\Game.exe"), None)
            .is_none());
        assert_eq!(
            entries
                .lookup(
                    Path::new(r"C:\WindowsApps\Publisher.Sample_2\play.exe"),
                    Some("publisher.sample_8wekyb3d8bbwe")
                )
                .unwrap()
                .id,
            "custom:store-game"
        );
        assert!(entries
            .lookup(Path::new(r"D:\Games\Duplicate.exe"), None)
            .is_none());
        assert!(entries.lookup(Path::new(r"D:\Game.exe"), None).is_none());
        assert!(entries
            .lookup(Path::new(r"D:\Games\Both.exe"), None)
            .is_none());
        assert!(entries
            .lookup(Path::new(r"D:\Games\Resource.exe"), None)
            .is_none());
        assert!(CustomEntries::parse(br#"{"games":[],"schema":"unsupported"}"#).is_none());
        assert!(CustomEntries::parse(&vec![b' '; MANIFEST_LIMIT as usize + 1]).is_none());
    }

    fn gdk_fixture() -> String {
        r#"<?xml version="1.0" encoding="utf-8"?>
        <Game configVersion="1">
          <Identity Name="Publisher.SampleGame" Publisher="CN=Example" Version="1.2.3.4"/>
          <ShellVisuals DefaultDisplayName="Sample &amp; Game"/>
          <ExecutableList>
            <Executable Name="Bin\Example.exe" TargetDeviceFamily="PC" Id="Game"/>
            <Executable Name="Bin\Extra.exe" TargetDeviceFamily="PC" Id="Extra" OverrideDisplayName="Sample Extra"/>
          </ExecutableList>
        </Game>"#.to_owned()
    }

    #[test]
    fn microsoft_game_config_requires_exact_retail_pc_exe_and_literal_title() {
        let root = Path::new(r"D:\XboxGames\Sample\Content");
        let game = Path::new(r"d:\xboxgames\sample\content\BIN\example.EXE");
        let source = gdk_fixture();
        let parse = |text: &str| parse_gdk_manifest(text.as_bytes(), root, game);
        let identified = parse(&source).expect("valid GDK manifest");
        assert_eq!(identified.id, "gdk:publisher_samplegame");
        assert_eq!(identified.title, "Sample & Game");
        assert_eq!(
            parse_gdk_manifest(
                source.as_bytes(),
                root,
                Path::new(r"D:\XboxGames\Sample\Content\Bin\Extra.exe")
            )
            .unwrap()
            .title,
            "Sample Extra"
        );
        for image in [
            r"D:\XboxGames\Sample\Content\Bin\helper.exe",
            r"D:\XboxGames\Sample\Content\Other\Example.exe",
            r"D:\XboxGames\Other\Content\Bin\Example.exe",
        ] {
            assert!(parse_gdk_manifest(source.as_bytes(), root, Path::new(image)).is_none());
        }
        for (from, to) in [
            ("configVersion=\"1\"", "configVersion=\"2\""),
            ("Publisher.SampleGame", "..\\wrong"),
            ("Sample &amp; Game", "ms-resource:name"),
            (r"Bin\Example.exe", r"..\Other\Example.exe"),
            (
                r"Bin\Example.exe",
                r"D:\XboxGames\Sample\Content\Bin\Example.exe",
            ),
            (
                "TargetDeviceFamily=\"PC\" Id=\"Game\"",
                "TargetDeviceFamily=\"Scarlett\" Id=\"Game\"",
            ),
            (
                "TargetDeviceFamily=\"PC\" Id=\"Game\"",
                "TargetDeviceFamily=\"PC\" Id=\"Game\" IsDevOnly=\"true\"",
            ),
            (r"Bin\Extra.exe", r"Bin\Example.exe"),
            ("<ExecutableList>", "<Other><ExecutableList>"),
            ("</ExecutableList>", "</ExecutableList></Other>"),
        ] {
            assert!(
                parse(&source.replacen(from, to, 1)).is_none(),
                "accepted invalid {from} -> {to}"
            );
        }
        let wrapped = source
            .replace("<ExecutableList>", "<Other><ExecutableList>")
            .replace("</ExecutableList>", "</ExecutableList></Other>");
        assert!(parse(&wrapped).is_none());
        assert!(parse(&source.replace(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>",
            "<!DOCTYPE Game [<!ENTITY x SYSTEM 'file:///private.txt'>]>"
        ))
        .is_none());
        assert!(parse(&source[..source.len() - 1]).is_none());
    }

    #[test]
    fn gdk_reader_checks_fixed_ancestor_manifest_not_unrelated_installations() {
        let dir = tempfile::tempdir().unwrap();
        let install = dir.path().join("Game");
        fs::create_dir_all(install.join("Bin")).unwrap();
        fs::write(install.join("MicrosoftGame.config"), gdk_fixture()).unwrap();
        assert_eq!(
            read_gdk_manifest(&install.join(r"Bin\Example.exe"))
                .unwrap()
                .title,
            "Sample & Game"
        );
        assert!(read_gdk_manifest(&install.join(r"Bin\Helper.exe")).is_none());
        let unrelated = dir.path().join("Unrelated");
        fs::create_dir(&unrelated).unwrap();
        assert!(read_gdk_manifest(&unrelated.join("Example.exe")).is_none());
    }

    #[test]
    fn alternating_tentative_games_cannot_keep_stale_game_forever() {
        let mut detector = Detector::default();
        let now = Instant::now();
        let a = GameInfo::new("a", "A");
        let b = GameInfo::new("b", "B");
        let c = GameInfo::new("c", "C");
        detector.observe(Some(a.clone()), now);
        detector.observe(Some(a.clone()), now + POLL_INTERVAL);
        assert_eq!(detector.current, a);
        for i in 2..12 {
            detector.observe(
                Some(if i % 2 == 0 { b.clone() } else { c.clone() }),
                now + Duration::from_secs(i),
            );
        }
        assert_eq!(detector.current.id, "desktop");
        detector.observe(Some(b.clone()), now + Duration::from_secs(12));
        detector.observe(Some(b.clone()), now + Duration::from_secs(13));
        assert_eq!(detector.current, b);
    }
    #[test]
    fn matching_steam_manifest_enriches_canonical_game_without_confusing_tools() {
        let mut game = known_game("fm.exe").unwrap();
        let tool = GameInfo::new("steam:1234", "Football Manager Editor");
        enrich_known_steam(&mut game, &tool);
        assert_eq!(game.art_key, "football-manager");
        let retail = GameInfo::new("steam:5678", "Football Manager 2027");
        enrich_known_steam(&mut game, &retail);
        assert_eq!(game.id, "football-manager");
        assert_eq!(game.title, "Football Manager 2027");
        assert_eq!(game.art_key, "steam:5678");
        let mut other = known_game("eldenring.exe").unwrap();
        enrich_known_steam(&mut other, &GameInfo::new("steam:9012", "Elden Ring"));
        assert_eq!(other.id, "elden-ring");
        assert_eq!(other.art_key, "steam:9012");
    }
    #[test]
    fn steam_shared_install_conflicts_are_ambiguous() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("appmanifest_12345.acf"),
            r#""AppState" {"appid" "12345" "name" "Synthetic A" "installdir" "SharedInstall"}"#,
        )
        .unwrap();
        assert_eq!(
            read_steam_manifest(dir.path(), OsStr::new("SharedInstall"))
                .unwrap()
                .id,
            "steam:12345"
        );
        fs::write(
            dir.path().join("appmanifest_67890.acf"),
            r#""AppState" {"appid" "67890" "name" "Synthetic B" "installdir" "SharedInstall"}"#,
        )
        .unwrap();
        assert!(read_steam_manifest(dir.path(), OsStr::new("SharedInstall")).is_none());
    }
    #[test]
    fn manual_mapping_register_replace_remove_preserves_other_entries_and_privacy(
    ) -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join(MANUAL_MAPPING_FILE);
        let executable = root.path().join("SyntheticGame.exe");
        // Use the current test executable, not any installed private game.
        let test_binary = std::env::current_exe()?;
        if fs::hard_link(&test_binary, &executable).is_err() {
            fs::copy(&test_binary, &executable)?;
        }
        fs::write(
            &path,
            br#"{"games":[{"path":"C:\\Synthetic\\Other.exe","id":"other","title":"Other Game"}]}"#,
        )?;
        let game = register_manual_game(root.path(), &executable, "A Synthetic Game")?;
        assert!(game.id.starts_with("custom:"));
        assert_eq!(game.title, "A Synthetic Game");
        let serialized = serde_json::to_string(&game)?;
        assert!(!serialized.contains("SyntheticGame.exe"));
        assert!(!serialized.contains(executable.file_name().unwrap().to_string_lossy().as_ref()));
        let updated = register_manual_game(root.path(), &executable, "Updated Game")?;
        assert_eq!(game.id, updated.id);
        let contents = fs::read(&path)?;
        let entries = CustomEntries::parse(&contents).unwrap();
        assert_eq!(entries.lookup(&executable, None), Some(updated));
        assert_eq!(
            entries
                .lookup(Path::new(r"C:\Synthetic\Other.exe"), None)
                .unwrap()
                .title,
            "Other Game"
        );
        remove_manual_game(root.path(), &executable)?;
        let entries = CustomEntries::parse(&fs::read(path)?).unwrap();
        assert!(entries.lookup(&executable, None).is_none());
        assert_eq!(
            entries
                .lookup(Path::new(r"C:\Synthetic\Other.exe"), None)
                .unwrap()
                .title,
            "Other Game"
        );
        assert!(executable.is_file());
        Ok(())
    }

    #[test]
    fn manual_mapping_rejects_bad_paths_bad_pe_and_preserves_malformed_files() -> anyhow::Result<()>
    {
        let root = tempfile::tempdir()?;
        let invalid = root.path().join("Invalid.exe");
        fs::write(&invalid, b"MZfake")?;
        for path in [
            Path::new("not-absolute.exe"),
            Path::new(r"\\server\share\app.exe"),
            Path::new(r"C:\games\..\app.exe"),
            &invalid,
        ] {
            assert!(register_manual_game(root.path(), path, "Game").is_err());
        }
        assert!(register_manual_game(root.path(), &invalid, "Private/Path").is_err());
        let executable = root.path().join("SyntheticGame.exe");
        let test_binary = std::env::current_exe()?;
        if fs::hard_link(&test_binary, &executable).is_err() {
            fs::copy(&test_binary, &executable)?;
        }
        let malformed = root.path().join(MANUAL_MAPPING_FILE);
        fs::write(&malformed, b"{broken")?;
        assert!(register_manual_game(root.path(), &executable, "Game").is_err());
        assert!(remove_manual_game(root.path(), &executable).is_err());
        assert_eq!(fs::read(malformed)?, b"{broken");
        Ok(())
    }

    #[test]
    fn process_identity_is_owned_and_liveness_works_for_self() {
        let process = ForegroundProcess::open(std::process::id()).unwrap();
        assert_eq!(process.pid, std::process::id());
        assert!(process.alive());
        assert!(process.image.is_absolute());
        fn send_sync<T: Send + Sync>() {}
        send_sync::<ForegroundProcess>();
    }

    #[test]
    fn clear_game_discards_confirmed_and_tentative_metadata() {
        let mut detector = Detector::default();
        let t = Instant::now();
        let game = GameInfo::new("roblox", "Roblox");
        detector.observe(Some(game.clone()), t);
        detector.observe(Some(game), t + POLL_INTERVAL);
        detector.icon_source = Some(PathBuf::from(r"C:\Synthetic\Example.exe"));
        detector.observe(
            Some(GameInfo::new("new-game", "New Game")),
            t + POLL_INTERVAL * 2,
        );
        detector.clear_game();
        assert_eq!(detector.current, GameInfo::default());
        assert!(detector.pending.is_none());
        assert!(detector.last_game.is_none());
        assert!(detector.icon_source.is_none());
        assert!(detector.confirmed_process.is_none());
    }

    #[test]
    fn stable_game_survives_short_alt_tab_then_expires() {
        let mut detector = Detector::default();
        let t = Instant::now();
        let game = GameInfo::new("roblox", "Roblox");
        detector.observe(Some(game.clone()), t);
        assert_eq!(detector.current.id, "desktop");
        detector.observe(Some(game.clone()), t + POLL_INTERVAL);
        assert_eq!(detector.current, game);
        detector.observe(None, t + Duration::from_secs(3));
        assert_eq!(detector.current, game);
        detector.observe(None, t + Duration::from_secs(10));
        assert_eq!(detector.current.id, "desktop");
    }
}
