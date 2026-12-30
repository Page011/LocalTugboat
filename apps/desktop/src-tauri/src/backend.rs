//! The desktop backend: Core + the PC library + keys + network + firewall, with no Tauri
//! types in it, so the whole thing runs (and is tested) without a window. `commands.rs` is the
//! thin Tauri layer over these methods; `lib.rs` wires the window, tray and plugins.

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard, TryLockError,
    },
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tugboat_core::{
    events::{Event, PairingEvent, SyncStatus},
    facade::{device_id_from_secret, NetworkConfig},
    names, ActivityEntry, Clock, Core, CoreConfig, DeviceId, FolderId, FolderKind, FolderView, ItemId, ItemQuery, ItemView, Page, Role, Settings, SystemClock,
    INBOX_ID,
};
use tokio::{sync::broadcast, task::JoinHandle};
use ts_rs::TS;

use crate::{
    drop::{self, DropLine, DropProgress, DropReport, DropState, DropTarget, NativeDrop},
    error::{CmdError, CmdResult},
    firewall::{self, FirewallInfo},
    keys::{self, KeyStore},
    library::{
        config::LibraryConfig,
        placement::{is_inside, PcLibrary},
        Library, LibraryOptions, LibraryStatus, Worker,
    },
    paths::{self, Paths},
    qr,
    tray::{self, TrayState},
    updates,
};

/// Event names the webview listens for (apps/desktop/src/lib/api.ts mirrors these).
pub mod ev {
    /// `tugboat_core::Event`.
    pub const CORE: &str = "core-event";
    /// `LibraryStatus`.
    pub const LIBRARY: &str = "library-status";
    /// `FirewallInfo`.
    pub const FIREWALL: &str = "firewall-status";
    /// The event stream lagged: re-read everything on screen.
    pub const RESYNC: &str = "resync";
    /// `TrayState`.
    pub const TRAY: &str = "tray-state";
    /// `DropState`: files dragged over the window (the overlay names the target).
    pub const DROP_STATE: &str = "drop-state";
    /// `DropProgress`: how far the file being copied is.
    pub const DROP_PROGRESS: &str = "drop-progress";
    /// `DropReport`: what the drop did.
    pub const DROP_RESULT: &str = "drop-result";
    /// `UpdateReady`: a newer version is downloaded and verified. Null: it is not offered any more.
    pub const UPDATE_READY: &str = "update-ready";
}

/// Where backend events go: the Tauri window, or a list in a test.
pub trait Emitter: Send + Sync + 'static {
    fn emit(&self, event: &str, payload: serde_json::Value);
    /// The tray icon and tooltip should show this.
    fn tray(&self, state: TrayState, tooltip: &str);
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct AppInfo {
    pub version: String,
    pub device_name: String,
    /// This PC's own device id: the activity list uses it to tell "This PC" from a former phone.
    pub device_id: DeviceId,
    /// The UDP address the endpoint is bound to.
    pub bind: String,
    /// Set when the network could not start (port in use, no interface): sync is down.
    pub network_error: Option<String>,
    pub data_dir: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PairedDevice {
    pub id: DeviceId,
    pub name: String,
    #[ts(type = "number | null")]
    pub paired_at: Option<i64>,
    #[ts(type = "number | null")]
    pub last_seen_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PairingStart {
    /// The QR as SVG text, black on white.
    pub svg: String,
    /// The same payload as text (for the fake-phone tool and "copy pairing text").
    pub payload: String,
    /// PC clock, unix ms: when the QR stops working.
    #[ts(type = "number")]
    pub expires_at: i64,
}

pub struct StartOptions {
    pub paths: Paths,
    /// Value of TUGBOAT_BIND, if set.
    pub bind_env: Option<String>,
    pub app_version: String,
    pub device_name: String,
    pub library: LibraryOptions,
    pub mdns: bool,
    /// Tests skip the COM firewall query.
    pub check_firewall: bool,
}

struct Shared {
    emitter: Arc<dyn Emitter>,
    /// The library thread, told to scan when Core's records change (see `Worker::poke`).
    worker: Arc<Mutex<Option<Worker>>>,
    tray: Mutex<Option<TrayState>>,
    pairing_open: AtomicBool,
    /// A linked device refused this PC because it is the older side ("Update Tugboat on the PC"): the update
    /// check looks for a newer version soon (see `updates::decide`). Cleared when a check starts.
    update_hint: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    fn emit<T: Serialize>(&self, name: &str, payload: &T) {
        match serde_json::to_value(payload) {
            Ok(v) => self.emitter.emit(name, v),
            Err(e) => tracing::error!("event {name} could not be serialised: {e}"),
        }
    }

    fn set_tray(&self, s: &SyncStatus) {
        let state = tray::tray_state(s);
        // The tooltip carries the peer and counts, so it is refreshed on every status.
        self.emitter.tray(state, &tray::tooltip(state, s));
        let changed = lock(&self.tray).replace(state) != Some(state);
        if changed {
            self.emit(ev::TRAY, &state);
        }
    }

    fn on_core_event(&self, e: &Event) {
        match e {
            Event::Sync(s) => {
                if updates::needs_pc_update(s) {
                    self.update_hint.store(true, Ordering::SeqCst);
                }
                self.set_tray(s);
            }
            Event::ItemsChanged { .. } | Event::FoldersChanged => {
                if let Some(w) = lock(&self.worker).as_ref() {
                    w.poke();
                }
            }
            Event::Pairing(PairingEvent::WindowOpen { .. }) => self.pairing_open.store(true, Ordering::SeqCst),
            Event::Pairing(PairingEvent::Completed { .. } | PairingEvent::Cancelled { .. }) => self.pairing_open.store(false, Ordering::SeqCst),
            _ => {}
        }
        self.emit(ev::CORE, e);
    }
}

/// The drag in progress. `seq` changes with every Enter, Leave and Drop, so the answer of an Enter that was
/// looked up on a worker thread is dropped when its drag has already ended.
#[derive(Default)]
struct Drag {
    seq: u64,
    target: Option<DropTarget>,
}

pub struct Backend {
    pub core: Core,
    pub library: Library,
    pub place: Arc<PcLibrary>,
    pub paths: Paths,
    shared: Arc<Shared>,
    worker: Arc<Mutex<Option<Worker>>>,
    firewall: Arc<Mutex<FirewallInfo>>,
    secret: [u8; 32],
    bind_env: Option<String>,
    mdns: bool,
    app_version: String,
    bind: Mutex<SocketAddr>,
    network_error: Mutex<Option<String>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    /// The folder the gallery is showing (None = Inbox), set by the UI. Only a folder id: never a path.
    drop_view: Mutex<Option<FolderId>>,
    /// The drag over the window: which one it is, and the target its overlay named.
    drag: Mutex<Drag>,
    /// One drop copies at a time; a second waits its turn. An update install holds it too (see `hold_copies`).
    drop_run: Mutex<()>,
    /// The library thread and the network are stopped for an update install (see `quiesce`).
    quiesced: AtomicBool,
}

impl Backend {
    /// Start everything. Must run inside a tokio runtime (Core's network tasks spawn on it).
    /// Errors here are fatal for the app (database newer than the app, key store failing,
    /// unreadable library config); a network that cannot start is NOT fatal: it is reported
    /// through `AppInfo.network_error` and an error event.
    pub async fn start(opts: StartOptions, keystore: &dyn KeyStore, emitter: Arc<dyn Emitter>) -> Result<Arc<Backend>, String> {
        let paths = opts.paths.clone();
        std::fs::create_dir_all(&paths.data_dir).map_err(|e| format!("CANNOT CREATE {} - {e}", paths.data_dir.display()))?;
        let secret = keys::load_or_create(keystore).map_err(|e| e.to_string())?;
        let cfg = LibraryConfig::load(&paths.data_dir).map_err(|e| e.to_string())?;
        let place = Arc::new(PcLibrary::new(cfg.path.clone(), paths.bin_dir.clone(), cfg.dirs.clone()));

        let core_cfg = CoreConfig {
            data_dir: paths.data_dir.clone(),
            role: Role::Pc,
            self_id: device_id_from_secret(&secret),
            device_name: opts.device_name.clone(),
            app_version: opts.app_version.clone(),
        };
        let (core, rx) = Core::open_paused(core_cfg, Arc::new(SystemClock), place.clone(), cfg.asking()).map_err(|e| format!("{e}"))?;

        let worker: Arc<Mutex<Option<Worker>>> = Arc::new(Mutex::new(None));
        let shared = Arc::new(Shared {
            emitter: emitter.clone(),
            worker: worker.clone(),
            tray: Mutex::new(None),
            pairing_open: AtomicBool::new(false),
            update_hint: AtomicBool::new(false),
        });
        let notify_shared = shared.clone();
        let library = Library::open(
            core.clone(),
            place.clone(),
            paths.data_dir.clone(),
            cfg,
            &paths.default_library,
            opts.library.clone(),
            Box::new(move |s: &LibraryStatus| notify_shared.emit(ev::LIBRARY, s)),
        )
        .map_err(|e| format!("CANNOT PREPARE THE LIBRARY FOLDER - {e}"))?;

        let backend = Arc::new(Backend {
            core: core.clone(),
            library: library.clone(),
            place,
            paths,
            shared: shared.clone(),
            worker,
            firewall: Arc::new(Mutex::new(FirewallInfo::from_status(firewall::FirewallStatus::Ok))),
            secret,
            bind_env: opts.bind_env,
            mdns: opts.mdns,
            app_version: opts.app_version,
            bind: Mutex::new(SocketAddr::from(([0, 0, 0, 0], 0))),
            network_error: Mutex::new(None),
            tasks: Mutex::new(Vec::new()),
            drop_view: Mutex::new(None),
            drag: Mutex::new(Drag::default()),
            drop_run: Mutex::new(()),
            quiesced: AtomicBool::new(false),
        });

        // A quit during a drop leaves its temp copy in `.tugboat`, one during a cross-drive move a `.tugboat-move`
        // copy in the library: remove them.
        if let Some(root) = library.root() {
            let n = drop::clean_stale(&root);
            if n > 0 {
                tracing::info!("removed {n} unfinished drop or move copies");
            }
        }
        shared.set_tray(&core.status());
        *lock(&backend.worker) = Some(library.start());
        backend.restart_network().await;

        let mut tasks = lock(&backend.tasks);
        tasks.push(tokio::spawn(pump(rx, shared.clone(), core.clone())));
        tasks.push(tokio::spawn(ticker(core.clone(), shared.clone())));
        if opts.check_firewall {
            tasks.push(tokio::spawn(firewall_loop(backend.firewall.clone(), shared.clone(), core.clone())));
        }
        drop(tasks);
        Ok(backend)
    }

    /// Stop the tasks, the library worker and the network. Tests use it; the app just exits.
    pub async fn shutdown(&self) {
        for t in lock(&self.tasks).drain(..) {
            t.abort();
        }
        lock(&self.worker).take();
        self.core.stop_network().await;
    }

    /// Stop the library thread (it finishes the whole pass it is in, which takes minutes when many new files are being
    /// imported) and the network (the phone sees a clean disconnect, no transfer is cut half way), right before the
    /// update installer takes over. Quitting any other way just exits; the installer must not find files or a session
    /// in use. Undone by `resume` when the installer does not start (the user declined the Windows prompt).
    pub async fn quiesce(&self) {
        if self.quiesced.swap(true, Ordering::SeqCst) {
            return;
        }
        lock(&self.worker).take(); // drop joins the thread
        self.core.stop_network().await;
        tracing::info!("sync stopped for the update install");
    }

    /// Keeps drops from copying for as long as the guard lives. None when a drop is being copied or the library is
    /// being moved right now: the update installer ends this process, which would cut the copy without a word.
    pub fn hold_copies(&self) -> Option<MutexGuard<'_, ()>> {
        let turn = match self.drop_run.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => return None,
        };
        (!self.place.switching()).then_some(turn)
    }

    /// Start what `quiesce` stopped. Does nothing when `quiesce` did not run.
    pub async fn resume(&self) {
        if !self.quiesced.swap(false, Ordering::SeqCst) {
            return;
        }
        self.restart_worker();
        self.restart_network().await;
        tracing::info!("sync running again");
    }

    /// True when a linked device refused this PC as the older side since the last update check began.
    pub fn update_hint(&self) -> bool {
        self.shared.update_hint.load(Ordering::SeqCst)
    }

    /// An update check is starting: the refusal it was waiting for is being answered.
    pub fn clear_update_hint(&self) {
        self.shared.update_hint.store(false, Ordering::SeqCst);
    }

    /// (Re)start the network from the saved port and the bind override. A failure is stored
    /// and emitted, never dropped.
    pub async fn restart_network(&self) {
        self.core.stop_network().await;
        let result = async {
            let port = self.core.settings().map_err(|e| e.to_string())?.udp_port;
            let bind = paths::parse_bind(self.bind_env.as_deref(), port)?;
            *lock(&self.bind) = bind;
            self.core.start_network(NetworkConfig { bind, mdns: self.mdns, secret_key: self.secret }).await.map_err(|e| e.to_string())
        }
        .await;
        match result {
            Ok(()) => *lock(&self.network_error) = None,
            Err(e) => {
                let msg = format!("NETWORK NOT STARTED - {e}");
                tracing::error!("{msg}");
                *lock(&self.network_error) = Some(msg.clone());
                self.shared.emit(ev::CORE, &Event::Error { kind: "network".into(), message: msg });
            }
        }
    }

    // ---------- app ----------

    /// True for a QA run (TUGBOAT_PROFILE set): it must not register itself with Windows.
    pub fn paths_profile_active(&self) -> bool {
        self.paths.key_user != "pc-secret-key"
    }

    pub fn app_info(&self) -> AppInfo {
        AppInfo {
            version: self.app_version.clone(),
            device_name: self.core.config().device_name.clone(),
            device_id: self.core.config().self_id,
            bind: lock(&self.bind).to_string(),
            network_error: lock(&self.network_error).clone(),
            data_dir: self.paths.data_dir.display().to_string(),
        }
    }

    pub fn status(&self) -> SyncStatus {
        self.core.status()
    }

    // ---------- gallery, bin, activity ----------

    pub fn folders(&self) -> CmdResult<Vec<FolderView>> {
        Ok(self.core.folders()?)
    }

    pub fn items(&self, q: ItemQuery) -> CmdResult<Page<ItemView>> {
        Ok(self.core.items(&q)?)
    }

    pub fn set_pinned(&self, id: ItemId, pinned: bool) -> CmdResult<()> {
        Ok(self.core.set_pinned(id, pinned)?)
    }

    pub fn move_item(&self, id: ItemId, folder: FolderId) -> CmdResult<()> {
        Ok(self.core.move_item(id, folder)?)
    }

    pub fn rename_item(&self, id: ItemId, name: &str) -> CmdResult<()> {
        Ok(self.core.rename_item(id, name)?)
    }

    pub fn delete_item(&self, id: ItemId) -> CmdResult<()> {
        Ok(self.core.delete_item(id)?)
    }

    pub fn restore_item(&self, id: ItemId) -> CmdResult<()> {
        Ok(self.core.restore_item(id)?)
    }

    /// Delete forever: gone from the Bin here and on every linked device.
    pub fn purge_item(&self, id: ItemId) -> CmdResult<()> {
        Ok(self.core.purge_item(id)?)
    }

    /// Empty Bin: Delete forever for everything the Bin lists, if it still lists exactly the `shown` items
    /// (`token` names them) the confirmation asked about. Returns how many.
    pub fn empty_bin(&self, shown: u32, token: &str) -> CmdResult<u32> {
        Ok(self.core.empty_bin(shown, token)?)
    }

    /// How many items Empty Bin would delete, with the token naming them.
    pub fn bin_count(&self) -> CmdResult<tugboat_core::BinCount> {
        Ok(self.core.bin_count()?)
    }

    pub fn activity(&self, before: Option<i64>, limit: u32) -> CmdResult<Vec<ActivityEntry>> {
        Ok(self.core.activity(before, limit.clamp(1, 500))?)
    }

    /// The file of a held item, for "open" and "show in folder". Only a file that Core holds,
    /// inside the library or the Bin, whose name is not an always-refused one, is ever handed to the
    /// shell: the id comes from the webview, the path never does. Windows still applies its own
    /// "downloaded from another computer" check to a received program (the shell is asked, never
    /// told to skip the zone check).
    pub fn item_path(&self, id: ItemId) -> CmdResult<PathBuf> {
        let view = self.core.item(id)?.ok_or_else(|| CmdError::new("not_found", "ITEM NOT FOUND"))?;
        let path = PathBuf::from(view.path.ok_or_else(|| CmdError::new("not_held", "FILE IS NOT ON THIS PC"))?);
        let in_library = self.library.root().is_some_and(|r| is_inside(&r, &path));
        let file_name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if !(in_library || is_inside(&self.paths.bin_dir, &path)) || names::is_refused_name(&file_name) {
            return Err(CmdError::new("forbidden", "THAT FILE CANNOT BE OPENED"));
        }
        if !path.is_file() {
            return Err(CmdError::new("not_held", "FILE IS NOT ON THIS PC"));
        }
        Ok(path)
    }

    /// JPEG bytes of an item's thumbnail (served to the webview by the `snapthumb` scheme).
    pub fn thumbnail(&self, id: &str) -> Option<Vec<u8>> {
        let id = ItemId(uuid::Uuid::parse_str(id).ok()?);
        let view = self.core.item(id).ok().flatten()?;
        let path = PathBuf::from(view.thumb_path?);
        // Thumbnails live in one folder; anything else is not served.
        is_inside(&self.paths.data_dir.join("thumbs"), &path).then(|| std::fs::read(path).ok()).flatten()
    }

    // ---------- settings ----------

    pub fn settings(&self) -> CmdResult<Settings> {
        Ok(self.core.settings()?)
    }

    pub async fn save_settings(&self, s: Settings) -> CmdResult<()> {
        let old = self.core.settings()?;
        self.core.save_settings(&s)?;
        if old.udp_port != s.udp_port {
            self.restart_network().await;
        }
        Ok(())
    }

    // ---------- pairing ----------

    pub fn paired_device(&self) -> CmdResult<Option<PairedDevice>> {
        Ok(self.core.paired_device()?.map(|d| PairedDevice { id: d.id, name: d.name, paired_at: d.paired_at, last_seen_at: d.last_seen_at }))
    }

    /// Open the pairing window and draw its QR. An already paired phone is replaced only when
    /// the new pairing completes.
    pub fn pairing_begin(&self) -> CmdResult<PairingStart> {
        let replace = self.core.paired_device()?.is_some();
        let payload = self.core.begin_pairing(replace)?;
        let svg = qr::svg(&payload).map_err(|m| CmdError::new("qr", m))?;
        let expires_at = qr::expiry_of(&payload).ok_or_else(|| CmdError::new("qr", "PAIRING DATA HAS NO EXPIRY"))?;
        Ok(PairingStart { svg, payload, expires_at })
    }

    pub async fn pairing_confirm(&self, accept: bool) -> CmdResult<()> {
        Ok(self.core.confirm_pairing(accept).await?)
    }

    pub fn pairing_cancel(&self) {
        self.core.cancel_pairing();
    }

    pub async fn unpair(&self) -> CmdResult<()> {
        Ok(self.core.unpair().await?)
    }

    // ---------- library ----------

    pub fn library_status(&self) -> LibraryStatus {
        self.library.status()
    }

    fn restart_worker(&self) {
        let mut w = lock(&self.worker);
        w.take(); // drop joins the old thread
        *w = Some(self.library.start());
    }

    /// Held while the library changes place: the update installer would end this process half way through.
    fn hold_for_move(&self) -> CmdResult<MutexGuard<'_, ()>> {
        self.hold_copies().ok_or_else(|| CmdError::new("busy", "BUSY - files are being copied or an update is being installed, try again afterwards"))
    }

    pub fn library_choose(&self, path: &str, accept_cloud: bool) -> CmdResult<()> {
        let _held = self.hold_for_move()?;
        self.library.choose(Path::new(path), accept_cloud)?;
        self.restart_worker();
        Ok(())
    }

    pub fn library_locate(&self, path: &str) -> CmdResult<()> {
        let _held = self.hold_for_move()?;
        self.library.locate(Path::new(path))?;
        self.restart_worker();
        Ok(())
    }

    pub fn library_resolve_missing(&self, bin: bool) -> CmdResult<()> {
        self.library.resolve_missing(bin)?;
        self.library_rescan(); // files that came while the question was open were skipped
        Ok(())
    }

    /// A full scan on the library thread (the Rescan button).
    pub fn library_rescan(&self) {
        if let Some(w) = lock(&self.worker).as_ref() {
            w.request_scan(true);
        }
    }

    // ---------- drag and drop ----------

    /// The gallery tells which folder it shows (None = All = Inbox). Called on every change, and with
    /// None when the gallery is not on screen, so a drop on another screen says "Copy to Inbox".
    pub fn drop_target_set(&self, folder: Option<FolderId>) {
        *lock(&self.drop_view) = folder;
    }

    /// The folder a drop would land in right now: the viewed one when it is still a live folder,
    /// else Inbox.
    pub fn drop_target(&self) -> CmdResult<DropTarget> {
        let live = self.core.live_folders()?;
        let want = *lock(&self.drop_view);
        let pick = want.and_then(|w| live.iter().find(|(id, _, _)| *id == w)).or_else(|| live.iter().find(|(id, kind, _)| *id == INBOX_ID || *kind == FolderKind::Inbox));
        let (id, kind, name) = pick.cloned().ok_or_else(|| CmdError::new("not_found", "INBOX NOT FOUND"))?;
        Ok(DropTarget { id, kind, name })
    }

    /// Files entered the window. Called on the window's event thread, which must never wait for the database
    /// (Core holds it while it hashes a big file): the target is looked up on a worker thread, then fixed
    /// (the overlay names it) and sent to the overlay, unless the drag has ended meanwhile.
    pub fn drop_enter(self: &Arc<Self>, paths: Vec<PathBuf>) {
        let seq = {
            let mut d = lock(&self.drag);
            d.seq += 1;
            d.target = None;
            d.seq
        };
        let me = self.clone();
        let spawned = std::thread::Builder::new().name("tugboat-drag".into()).spawn(move || {
            let (files, folders) = drop::count_kinds(&paths);
            let found = me.drop_target();
            let mut d = lock(&me.drag);
            if d.seq != seq {
                return;
            }
            match found {
                Ok(t) => {
                    let state = DropState::Enter { files, folders, target_name: t.name.clone() };
                    d.target = Some(t);
                    me.shared.emit(ev::DROP_STATE, &state);
                }
                Err(e) => me.shared.emit(ev::CORE, &Event::Error { kind: "drop".into(), message: e.message }),
            }
        });
        if let Err(e) = spawned {
            tracing::error!("drag thread did not start: {e}");
        }
    }

    pub fn drop_leave(&self) {
        let mut d = lock(&self.drag);
        d.seq += 1;
        d.target = None;
        self.shared.emit(ev::DROP_STATE, &DropState::Leave);
    }

    /// The files were dropped: the drag is over (the overlay goes) and the folder it named is the one they go to.
    /// Called on the event thread at the moment of the drop, so a drop that waits behind another keeps its own
    /// folder whatever is dragged over the window later. None = the lookup had not finished: the folder on screen.
    pub fn drop_end(&self) -> Option<DropTarget> {
        let mut d = lock(&self.drag);
        d.seq += 1;
        let target = d.target.take();
        self.shared.emit(ev::DROP_STATE, &DropState::Leave);
        target
    }

    /// Files were dropped on `locked` (from `drop_end`): copy them (blocking: call off the UI thread). Always
    /// ends with one `drop-result`.
    pub fn drop_files(&self, files: NativeDrop, locked: Option<DropTarget>) -> DropReport {
        let _turn = loop {
            // The update installer is about to end this process: a drop that waited for it would be lost without a
            // word. Asked again on every try, because the install may begin while this drop waits.
            if self.quiesced.load(Ordering::SeqCst) {
                let reason = "NOT COPIED - an update is being installed, drop the files again afterwards".into();
                let report = DropReport { failed: vec![DropLine { name: String::new(), reason }], ..Default::default() };
                self.shared.emit(ev::DROP_RESULT, &report);
                return report;
            }
            match self.drop_run.try_lock() {
                Ok(turn) => break turn,
                Err(TryLockError::Poisoned(e)) => break e.into_inner(),
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(50)),
            }
        };
        let report = match locked.map(Ok).unwrap_or_else(|| self.drop_target()) {
            Ok(target) => {
                let shared = self.shared.clone();
                let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    drop::copy_dropped(&self.library, files, &target, &mut |p: DropProgress| shared.emit(ev::DROP_PROGRESS, &p))
                }));
                run.unwrap_or_else(|_| DropReport {
                    folder_name: target.name.clone(),
                    failed: vec![DropLine { name: String::new(), reason: "COPY FAILED - internal error, see the log".into() }],
                    ..Default::default()
                })
            }
            Err(e) => DropReport { failed: vec![DropLine { name: String::new(), reason: format!("COPY FAILED - {}", e.message) }], ..Default::default() },
        };
        self.shared.emit(ev::DROP_RESULT, &report);
        report
    }

    // ---------- firewall ----------

    pub fn firewall(&self) -> FirewallInfo {
        lock(&self.firewall).clone()
    }

    /// Ask the firewall now (blocking: call off the UI thread) and publish a change.
    pub fn firewall_recheck(&self) -> FirewallInfo {
        let info = firewall::check(self.core.settings().ok().map(|s| s.udp_port));
        set_firewall(&self.firewall, &self.shared, info.clone());
        info
    }

    /// The [Fix] button: elevated `netsh` adds the allow rule; the next check shows the result.
    pub fn firewall_fix(&self) -> CmdResult<()> {
        firewall::fix().map_err(|m| CmdError::new("firewall", m))
    }
}

fn set_firewall(slot: &Mutex<FirewallInfo>, shared: &Shared, info: FirewallInfo) {
    let changed = {
        let mut cur = lock(slot);
        let changed = *cur != info;
        *cur = info.clone();
        changed
    };
    if changed {
        shared.emit(ev::FIREWALL, &info);
    }
}

/// Core events to the UI (and the tray). A lagged receiver tells the UI to re-read.
async fn pump(mut rx: broadcast::Receiver<Event>, shared: Arc<Shared>, core: Core) {
    loop {
        match rx.recv().await {
            Ok(e) => shared.on_core_event(&e),
            Err(broadcast::error::RecvError::Lagged(n)) => {
                tracing::warn!("UI event stream lagged by {n}; asking the UI to re-read");
                shared.set_tray(&core.status());
                // The lost events may have held the window's open or close: ask Core.
                shared.pairing_open.store(core.pairing_open(), Ordering::SeqCst);
                shared.emitter.emit(ev::RESYNC, serde_json::Value::Null);
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

/// Core's timers: the Bin sweep at the next due time (at most a minute apart) and, while the
/// pairing window is open, once a second so an expired window closes on time.
async fn ticker(core: Core, shared: Arc<Shared>) {
    loop {
        let c = core.clone();
        let next = match tokio::task::spawn_blocking(move || c.tick()).await {
            Ok(Ok(next)) => next,
            Ok(Err(e)) => {
                shared.emit(ev::CORE, &Event::Error { kind: e.kind().into(), message: format!("BIN SWEEP FAILED - {e}") });
                None
            }
            Err(_) => return, // the runtime is shutting down
        };
        let wait_ms: i64 = if shared.pairing_open.load(Ordering::SeqCst) {
            1000
        } else {
            next.map_or(60_000, |t| (t - SystemClock.now_ms()).clamp(1000, 60_000))
        };
        tokio::time::sleep(Duration::from_millis(wait_ms as u64)).await;
    }
}

/// The firewall is checked at start and every 5 minutes (a policy refresh can change it).
async fn firewall_loop(slot: Arc<Mutex<FirewallInfo>>, shared: Arc<Shared>, core: Core) {
    loop {
        // Read the port each round: the user can change it in Settings.
        let port = core.settings().ok().map(|s| s.udp_port);
        match tokio::task::spawn_blocking(move || firewall::check(port)).await {
            Ok(info) => set_firewall(&slot, &shared, info),
            Err(_) => return,
        }
        tokio::time::sleep(Duration::from_secs(300)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tugboat_core::events::SyncState;

    struct Quiet;
    impl Emitter for Quiet {
        fn emit(&self, _event: &str, _payload: serde_json::Value) {}
        fn tray(&self, _state: TrayState, _tooltip: &str) {}
    }

    fn shared() -> Shared {
        Shared {
            emitter: Arc::new(Quiet),
            worker: Arc::new(Mutex::new(None)),
            tray: Mutex::new(None),
            pairing_open: AtomicBool::new(false),
            update_hint: AtomicBool::new(false),
        }
    }

    fn sync(state: SyncState, message: Option<&str>) -> Event {
        Event::Sync(SyncStatus { state, peer_name: None, last_synced_at: None, waiting: 0, downloading: 0, storage_low: false, message: message.map(Into::into), devices: Vec::new() })
    }

    /// The update check is told when a linked device refused this PC as the older side, and only then.
    #[test]
    fn a_refusal_that_names_the_pc_sets_the_update_hint() {
        let s = shared();
        s.on_core_event(&sync(SyncState::Synced, None));
        s.on_core_event(&sync(SyncState::Refused, Some("Update Tugboat on the phone")));
        assert!(!s.update_hint.load(Ordering::SeqCst), "the phone must update, not this PC");
        s.on_core_event(&sync(SyncState::Refused, Some("Update Tugboat on the PC")));
        assert!(s.update_hint.load(Ordering::SeqCst));
        // A later status does not clear it: only a started check does.
        s.on_core_event(&sync(SyncState::Offline, None));
        assert!(s.update_hint.load(Ordering::SeqCst));
    }
}
