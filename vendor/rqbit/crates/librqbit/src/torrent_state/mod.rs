pub mod initializing;
pub mod live;
pub mod paused;
pub mod stats;
mod streaming;
pub mod utils;

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::Context;
use anyhow::bail;
use arc_swap::ArcSwapOption;
use buffers::ByteBufOwned;
use bytes::Bytes;
use futures::FutureExt;
use futures::future::BoxFuture;
use librqbit_core::hash_id::Id20;
use librqbit_core::lengths::Lengths;

use librqbit_core::spawn_utils::spawn_with_cancel;
use librqbit_core::torrent_metainfo::ValidatedTorrentMetaV1Info;
pub use live::*;
use parking_lot::RwLock;

use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_stream::StreamExt;
use tokio_util::sync::CancellationToken;
use tracing::debug;
use tracing::debug_span;
use tracing::trace;
use tracing::warn;

use crate::Session;
use crate::chunk_tracker::ChunkTracker;
use crate::file_info::FileInfo;
use crate::limits::LimitsConfig;
use crate::session::TorrentId;
use crate::spawn_utils::BlockingSpawner;
use crate::storage::BoxStorageFactory;
use crate::stream_connect::StreamConnector;
use crate::torrent_state::stats::LiveStats;
use crate::type_aliases::FileInfos;
use crate::type_aliases::TorrentPeerStream;

use initializing::TorrentStateInitializing;

use self::paused::TorrentStatePaused;
pub use self::stats::{TorrentStats, TorrentStatsState};
pub use self::streaming::FileStream;

/// Bounded, ordered piece observations. Availability counts remote peers only.
#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PieceMap {
    pub total_pieces: u32,
    pub verified_pieces: u32,
    pub availability: Option<f64>,
    pub bins: Vec<PieceMapBin>,
}

#[derive(Clone, Debug, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PieceMapBin {
    pub pieces: u32,
    pub verified: u32,
    pub downloading: u32,
    pub minimum_availability: u32,
    /// Missing locally and absent from all connected peers. None while paused.
    pub unavailable_pieces: Option<u32>,
}

impl PieceMap {
    fn collect(total: u32, remote: bool, pieces: impl Iterator<Item = (bool, bool, u32)>) -> Self {
        let mut bins = vec![
            PieceMapBin {
                minimum_availability: u32::MAX,
                unavailable_pieces: remote.then_some(0),
                ..Default::default()
            };
            (total as usize).min(512)
        ];
        let mut verified_pieces = 0;
        let mut minimum = u32::MAX;
        let mut at_minimum = 0u32;
        for (index, (verified, downloading, available)) in pieces.take(total as usize).enumerate() {
            let bin = &mut bins[index * (total as usize).min(512) / total as usize];
            bin.pieces += 1;
            bin.verified += u32::from(verified);
            bin.downloading += u32::from(!verified && downloading);
            bin.minimum_availability = bin.minimum_availability.min(available);
            if !verified
                && available == 0
                && let Some(count) = bin.unavailable_pieces.as_mut()
            {
                *count += 1;
            }
            verified_pieces += u32::from(verified);
            if available < minimum {
                minimum = available;
                at_minimum = 1;
            } else if available == minimum {
                at_minimum += 1;
            }
        }
        Self {
            total_pieces: total,
            verified_pieces,
            availability: (remote && total > 0)
                .then(|| minimum as f64 + 1.0 - at_minimum as f64 / total as f64),
            bins,
        }
    }
}

#[cfg(test)]
mod piece_map_tests {
    use super::PieceMap;

    #[test]
    fn gaps_require_the_same_piece_to_be_missing_locally_and_remotely() {
        let map = PieceMap::collect(
            1024,
            true,
            (0..1024).map(|i| match i {
                0 | 3 => (true, false, 0),
                2 => (false, false, 0),
                _ => (false, false, 2),
            }),
        );
        assert_eq!(map.bins[0].minimum_availability, 0);
        assert_eq!(map.bins[0].unavailable_pieces, Some(0));
        assert_eq!(map.bins[1].unavailable_pieces, Some(1));
        let paused = PieceMap::collect(1, false, [(false, false, 0)].into_iter());
        assert_eq!(paused.bins[0].unavailable_pieces, None);
    }

    #[test]
    fn piece_map_preserves_order_and_distributed_copies() {
        let map = PieceMap::collect(
            4,
            true,
            [
                (true, true, 2),
                (false, true, 3),
                (false, false, 4),
                (true, false, 2),
            ]
            .into_iter(),
        );
        assert_eq!(map.verified_pieces, 2);
        assert_eq!(map.availability, Some(2.5));
        assert_eq!(map.bins[0].downloading, 0);
        assert_eq!(map.bins[1].downloading, 1);
        assert_eq!(map.bins[2].minimum_availability, 4);
    }

    #[test]
    fn piece_map_is_bounded_and_keeps_rare_missing_pieces_visible() {
        let map = PieceMap::collect(
            100_003,
            true,
            (0..100_003).map(|i| (i % 2 == 0, false, if i == 100_002 { 0 } else { 30 })),
        );
        assert_eq!(map.bins.len(), 512);
        assert_eq!(map.bins.iter().map(|b| b.pieces).sum::<u32>(), 100_003);
        assert_eq!(map.bins.iter().map(|b| b.verified).sum::<u32>(), 50_002);
        assert_eq!(map.bins.last().unwrap().minimum_availability, 0);
        assert!(map.availability.unwrap() < 1.0);
        assert_eq!(
            PieceMap::collect(0, true, std::iter::empty()).availability,
            None
        );
        assert_eq!(
            PieceMap::collect(1, false, [(false, false, 0)].into_iter()).availability,
            None
        );
        assert_eq!(
            PieceMap::collect(1, true, [(false, false, 0)].into_iter()).availability,
            Some(0.0)
        );
    }
}

// State machine transitions.
//
// - error -> initializing
// - initializing -> paused
// - paused -> live
// - live -> paused
//
// - initializing -> error
// - live -> error
pub enum ManagedTorrentState {
    Initializing(Arc<TorrentStateInitializing>),
    Paused(TorrentStatePaused),
    Live(Arc<TorrentStateLive>),
    Error(anyhow::Error),

    // This is used when swapping between states, outside world should never see it.
    None,
}

impl ManagedTorrentState {
    pub fn name(&self) -> &'static str {
        match self {
            ManagedTorrentState::Initializing(_) => "initializing",
            ManagedTorrentState::Paused(_) => "paused",
            ManagedTorrentState::Live(_) => "live",
            ManagedTorrentState::Error(_) => "error",
            ManagedTorrentState::None => "<invalid: none>",
        }
    }

    fn assert_paused(self) -> TorrentStatePaused {
        match self {
            Self::Paused(paused) => paused,
            _ => panic!("Expected paused state"),
        }
    }

    pub(crate) fn take(&mut self) -> Self {
        std::mem::replace(self, Self::None)
    }
}

pub(crate) struct ManagedTorrentLocked {
    // The torrent might not be in "paused" state technically,
    // but the intention might be for it to stay paused.
    //
    // This should change only on "unpause".
    pub(crate) paused: bool,
    pub(crate) queued: bool,
    pub(crate) state: ManagedTorrentState,
    pub(crate) only_files: Option<Vec<usize>>,
    // Retain a peer stream supplied while an initial file check is already in flight
    // so unpausing mid-check does not start Live with peer_rx = None.
    pub(crate) pending_peer_rx: parking_lot::Mutex<Option<TorrentPeerStream>>,
}

#[derive(Default)]
pub(crate) struct ManagedTorrentOptions {
    pub force_tracker_interval: Option<Duration>,
    pub peer_connect_timeout: Option<Duration>,
    pub peer_read_write_timeout: Option<Duration>,
    pub allow_overwrite: AtomicBool,
    pub output_folder: RwLock<PathBuf>,
    pub file_names: RwLock<HashMap<usize, PathBuf>>,
    pub selected_files: RwLock<Option<Vec<usize>>>,
    pub file_priorities: RwLock<Vec<u8>>,
    pub piece_preferences: RwLock<(bool, bool)>,
    pub ratelimits: LimitsConfig,
    pub initial_peers: Vec<SocketAddr>,
    pub peer_limit: Option<usize>,
    #[cfg(feature = "disable-upload")]
    pub _disable_upload: bool,
}

impl ManagedTorrentOptions {
    #[cfg(feature = "disable-upload")]
    pub fn disable_upload(&self) -> bool {
        self._disable_upload
    }

    #[cfg(not(feature = "disable-upload"))]
    pub const fn disable_upload(&self) -> bool {
        false
    }
}

// Torrent bencodee "info" + some precomputed fields based on it for frequent access.
pub struct TorrentMetadata {
    pub info: ValidatedTorrentMetaV1Info<ByteBufOwned>,
    pub torrent_bytes: Bytes,
    pub info_bytes: Bytes,
    pub v1_info_hash: Id20,
    pub file_infos: FileInfos,
}

impl TorrentMetadata {
    pub(crate) fn new(
        info: ValidatedTorrentMetaV1Info<ByteBufOwned>,
        torrent_bytes: Bytes,
        info_bytes: Bytes,
    ) -> anyhow::Result<Self> {
        let file_infos = info
            .iter_file_details_ext()
            .map(|fd| {
                Ok::<_, anyhow::Error>(FileInfo {
                    relative_filename: fd.details.filename.to_pathbuf(),
                    offset_in_torrent: fd.offset,
                    piece_range: fd.pieces,
                    len: fd.details.len,
                    attrs: fd.details.attrs(),
                })
            })
            .collect::<anyhow::Result<Vec<FileInfo>>>()?;

        use sha1w::ISha1;
        let mut hash = sha1w::Sha1::new();
        hash.update(&info_bytes);
        let v1_info_hash = Id20::new(hash.finish());
        Ok(Self {
            info,
            torrent_bytes,
            v1_info_hash,
            info_bytes,
            file_infos,
        })
    }

    pub fn lengths(&self) -> &Lengths {
        self.info.lengths()
    }
}

/// Network payload totals retained across live, paused, and checking states.
#[derive(Default)]
pub struct PayloadCounters {
    pub downloaded: AtomicU64,
    pub uploaded: AtomicU64,
}

/// Common information about torrent shared among all possible states.
///
// The reason it's not inlined into ManagedTorrent is to break the Arc cycle:
// ManagedTorrent contains the current torrent state, which in turn needs access to a bunch
// of stuff, but it shouldn't access the state.
pub struct ManagedTorrentShared {
    pub id: TorrentId,
    pub payload_counters: PayloadCounters,
    pub tracker_event_sequence: AtomicU64,
    pub tracker_events: parking_lot::Mutex<std::collections::VecDeque<(u64, u64, String, String)>>,
    pub tracker_observations: parking_lot::RwLock<
        std::collections::HashMap<String, (String, tracker_comms::TrackerObservation)>,
    >,
    pub info_hash: Id20,
    pub(crate) spawner: BlockingSpawner,
    pub trackers: HashSet<url::Url>,
    pub peer_id: Id20,
    pub span: tracing::Span,
    pub(crate) options: ManagedTorrentOptions,
    pub(crate) connector: Arc<StreamConnector>,
    pub(crate) storage_factory: BoxStorageFactory,
    pub(crate) session: Weak<Session>,

    // "dn" from magnet link
    pub(crate) magnet_name: Option<String>,

    pub(crate) client_name_and_version: String,
}

impl ManagedTorrentShared {
    pub(crate) fn client_name_and_version(&self) -> &str {
        &self.client_name_and_version
    }
}

pub struct ManagedTorrent {
    // Static torrent configuration that doesn't change.
    pub shared: Arc<ManagedTorrentShared>,
    // Torrent metadata. Maybe be None when the magnet is resolving (not implemented yet)
    pub metadata: ArcSwapOption<TorrentMetadata>,
    pub(crate) state_change_notify: Notify,
    pub(crate) locked: RwLock<ManagedTorrentLocked>,
}

impl ManagedTorrent {
    pub fn id(&self) -> TorrentId {
        self.shared.id
    }

    pub fn name(&self) -> Option<String> {
        if let Some(m) = &*self.metadata.load() {
            return m
                .info
                .name()
                .map(|n| n.into_owned())
                .or_else(|| self.shared.magnet_name.clone());
        }
        self.shared.magnet_name.clone()
    }

    pub fn shared(&self) -> &ManagedTorrentShared {
        &self.shared
    }

    /// The resolved on-disk folder this torrent's files are written under.
    pub fn output_folder(&self) -> PathBuf {
        self.shared.options.output_folder.read().clone()
    }

    pub fn file_names(&self) -> HashMap<usize, PathBuf> {
        self.shared.options.file_names.read().clone()
    }
    pub fn file_priorities(&self) -> Vec<u8> {
        self.shared.options.file_priorities.read().clone()
    }
    /// Sequential and first/last-piece preferences, read as one consistent pair.
    pub fn piece_preferences(&self) -> (bool, bool) {
        *self.shared.options.piece_preferences.read()
    }

    pub fn is_queued(&self) -> bool {
        self.locked.read().queued
    }

    /// Stop peer I/O without changing durable user pause intent.
    pub fn quiesce(&self) -> anyhow::Result<()> {
        let mut g = self.locked.write();
        match &g.state {
            ManagedTorrentState::Live(live) => g.state = ManagedTorrentState::Paused(live.pause()?),
            ManagedTorrentState::Initializing(_) => bail!("Wait for file verification to finish."),
            ManagedTorrentState::None => bail!("torrent is unavailable"),
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn set_queued(&self, queued: bool) -> anyhow::Result<()> {
        {
            let mut g = self.locked.write();
            if matches!(g.state, ManagedTorrentState::Initializing(_)) {
                g.queued = queued;
                return Ok(());
            }
        }
        if queued {
            self.quiesce()?;
        }
        self.locked.write().queued = queued;
        Ok(())
    }

    pub fn replace_file_priorities(&self, priorities: Vec<u8>) -> anyhow::Result<()> {
        let count = self
            .metadata
            .load()
            .as_ref()
            .context("metadata unavailable")?
            .file_infos
            .len();
        anyhow::ensure!(
            priorities.len() == count && priorities.iter().all(|p| *p <= 2),
            "Invalid file priorities"
        );
        *self.shared.options.file_priorities.write() = priorities;
        Ok(())
    }

    /// Commit persistence before deleting any source bytes. Reopen with a full hash.
    pub fn replace_storage_layout(
        &self,
        root: PathBuf,
        names: HashMap<usize, PathBuf>,
    ) -> anyhow::Result<()> {
        self.quiesce()?;
        let mut g = self.locked.write();
        *self.shared.options.output_folder.write() = root;
        *self.shared.options.file_names.write() = names;
        g.state = ManagedTorrentState::Error(anyhow::anyhow!("Verifying the new file location"));
        Ok(())
    }

    pub fn with_metadata<R>(
        &self,
        mut f: impl FnMut(&Arc<TorrentMetadata>) -> R,
    ) -> anyhow::Result<R> {
        let r = self.metadata.load();
        let r = r.as_ref().context("torrent is not resolved")?;
        Ok(f(r))
    }

    pub fn info_hash(&self) -> Id20 {
        self.shared.info_hash
    }

    pub fn only_files(&self) -> Option<Vec<usize>> {
        self.locked.read().only_files.clone()
    }

    #[cfg(unix)]
    pub fn opened_file_identities(&self) -> Vec<(PathBuf, (u64, u64, Option<(u64, u32)>))> {
        match &self.locked.read().state {
            ManagedTorrentState::Initializing(init) => init.files.opened_file_identities(),
            ManagedTorrentState::Paused(paused) => paused.files.opened_file_identities(),
            ManagedTorrentState::Live(live) => live.files.opened_file_identities(),
            ManagedTorrentState::Error(_) | ManagedTorrentState::None => Vec::new(),
        }
    }

    pub fn with_state<R>(&self, f: impl FnOnce(&ManagedTorrentState) -> R) -> R {
        f(&self.locked.read().state)
    }

    pub(crate) fn with_state_mut<R>(&self, f: impl FnOnce(&mut ManagedTorrentState) -> R) -> R {
        f(&mut self.locked.write().state)
    }

    pub(crate) fn with_chunk_tracker<R>(
        &self,
        f: impl FnOnce(&ChunkTracker) -> R,
    ) -> anyhow::Result<R> {
        let g = self.locked.read();
        match &g.state {
            ManagedTorrentState::Paused(p) => Ok(f(&p.chunk_tracker)),
            ManagedTorrentState::Live(l) => Ok(f(l
                .lock_read("chunk_tracker")
                .get_chunks()
                .context("error getting chunks")?)),
            _ => bail!("no chunk tracker, torrent neither paused nor live"),
        }
    }

    /// Sample only when requested by the selected torrent's General tab.
    pub fn piece_map(&self) -> Option<PieceMap> {
        self.with_state(|state| match state {
            ManagedTorrentState::Live(live) => live.piece_map(),
            ManagedTorrentState::Paused(paused) => {
                let chunks = &paused.chunk_tracker;
                let total = chunks.get_lengths().total_pieces();
                let have = chunks.get_have_pieces().as_slice();
                Some(PieceMap::collect(
                    total,
                    false,
                    (0..total as usize).map(|i| (have[i], false, 0)),
                ))
            }
            _ => None,
        })
    }

    /// Get the live state if the torrent is live.
    pub fn live(&self) -> Option<Arc<TorrentStateLive>> {
        let g = self.locked.read();
        match &g.state {
            ManagedTorrentState::Live(live) => Some(live.clone()),
            _ => None,
        }
    }

    // Get live torrent but wait a bit until it's initialized if it is
    pub(crate) async fn live_wait_initializing(
        &self,
        duration: Duration,
    ) -> Option<Arc<TorrentStateLive>> {
        timeout(duration, self.wait_until_initialized())
            .await
            .ok()?
            .ok()?;
        self.live()
    }

    fn stop_with_error(&self, error: anyhow::Error, generation: &Weak<TorrentStateLive>) {
        let mut g = self.locked.write();
        // A queued error from a prior peer generation must not overwrite a
        // subsequent recheck, queue suspension, or storage-layout transition.
        if !matches!(&g.state, ManagedTorrentState::Live(live) if Weak::ptr_eq(&Arc::downgrade(live), generation))
        {
            return;
        }

        match g.state.take() {
            ManagedTorrentState::Live(live) => {
                if let Err(err) = live.pause() {
                    warn!(
                        id = self.shared.id,
                        info_hash = ?self.shared.info_hash,
                        "error pausing live torrent during fatal error handling: {err:#}",
                    );
                }
            }
            ManagedTorrentState::Error(e) => {
                warn!(
                    id = self.shared.id,
                    info_hash = ?self.shared.info_hash,
                    "bug: torrent already was in error state when trying to stop it. Previous error was: {e:#}",
                );
            }
            ManagedTorrentState::None => {
                warn!(
                    id = self.shared.id,
                    info_hash = ?self.shared.info_hash,
                    "bug: torrent encountered in None state during fatal error handling"
                )
            }
            _ => {}
        };

        self.state_change_notify.notify_waiters();

        g.state = ManagedTorrentState::Error(error)
    }

    /// peer_rx: the peer stream. If start_paused=false, must be set.
    /// start_paused: if set, the torrent will initialize (check file integrity), but will not start
    pub(crate) fn start(
        self: &Arc<Self>,
        peer_rx: Option<TorrentPeerStream>,
        start_paused: bool,
    ) -> anyhow::Result<()> {
        fn _start<'a>(
            t: &'a Arc<ManagedTorrent>,
            peer_rx: Option<TorrentPeerStream>,
            start_paused: bool,
            session: Arc<Session>,
            g: Option<parking_lot::RwLockWriteGuard<'a, ManagedTorrentLocked>>,
            token: CancellationToken,
        ) -> anyhow::Result<()> {
            let mut g = g.unwrap_or_else(|| t.locked.write());

            match &g.state {
                ManagedTorrentState::Live(_) => {
                    bail!("torrent is already live");
                }
                ManagedTorrentState::Initializing(init) => {
                    let init = init.clone();
                    init.clear_pause_request();
                    if let Some(rx) = peer_rx {
                        *g.pending_peer_rx.lock() = Some(rx);
                    }
                    if !init.try_start_check() {
                        return Ok(());
                    }
                    let peer_rx = g.pending_peer_rx.lock().take();

                    let t = t.clone();
                    let span = t.shared().span.clone();
                    let token = token.clone();

                    let task_owner = session.clone();
                    let task = spawn_with_cancel(
                        debug_span!(parent: span.clone(), "initialize_and_start"),
                        "initialize_and_start",
                        token.clone(),
                        async move {
                            let concurrent_init_semaphore =
                                session.concurrent_initialize_semaphore.clone();
                            let _permit = concurrent_init_semaphore
                                .acquire()
                                .await
                                .context("bug: concurrent init semaphore was closed")?;

                            let check_result = init.check().await;
                            init.finish_check();

                            match check_result {
                                Ok(paused) => {
                                    let mut g = t.locked.write();
                                    if let ManagedTorrentState::Initializing(_) = &g.state {
                                    } else {
                                        debug!(
                                            "no need to start torrent anymore, as it switched state from initializing"
                                        );
                                        return Ok(());
                                    }

                                    let start_paused = g.paused;
                                    let peer_rx =
                                        peer_rx.or_else(|| g.pending_peer_rx.lock().take());
                                    g.state = ManagedTorrentState::Paused(paused);
                                    t.state_change_notify.notify_waiters();
                                    _start(&t, peer_rx, start_paused, session, Some(g), token)
                                }
                                Err(err) => {
                                    let was_paused_abort = err
                                        .downcast_ref::<crate::file_ops::InitialCheckPaused>()
                                        .is_some();
                                    let mut g = t.locked.write();
                                    if init.is_pause_requested() || was_paused_abort {
                                        let peer_rx =
                                            peer_rx.or_else(|| g.pending_peer_rx.lock().take());
                                        if was_paused_abort
                                            && !g.paused
                                            && !g.queued
                                            && matches!(
                                                &g.state,
                                                ManagedTorrentState::Initializing(_)
                                            )
                                        {
                                            debug!(
                                                "initial check aborted during pause, restarting unpaused torrent"
                                            );
                                            return _start(
                                                &t,
                                                peer_rx,
                                                false,
                                                session,
                                                Some(g),
                                                token,
                                            );
                                        }
                                        if let Some(rx) = peer_rx {
                                            *g.pending_peer_rx.lock() = Some(rx);
                                        }
                                        debug!("initial check paused");
                                        t.state_change_notify.notify_waiters();
                                        return Ok(());
                                    }

                                    let result = anyhow::anyhow!("{:?}", err);
                                    g.state = ManagedTorrentState::Error(err);
                                    t.state_change_notify.notify_waiters();
                                    Err(result)
                                }
                            }
                        },
                    );
                    task_owner.track_task(task);
                    Ok(())
                }
                ManagedTorrentState::Paused(_) => {
                    if start_paused || g.queued {
                        return Ok(());
                    }
                    let paused = g.state.take().assert_paused();
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    let live = TorrentStateLive::new(paused, tx, token.clone())?;
                    g.state = ManagedTorrentState::Live(live.clone());
                    t.state_change_notify.notify_waiters();

                    spawn_fatal_errors_receiver(t, Arc::downgrade(&live), rx, token);
                    if let Some(peer_rx) = peer_rx {
                        spawn_peer_adder(&live, peer_rx);
                    }
                    Ok(())
                }
                ManagedTorrentState::Error(_) => {
                    let metadata = t.metadata.load_full().expect("TODO");
                    let initializing = Arc::new(TorrentStateInitializing::new(
                        t.shared.clone(),
                        metadata.clone(),
                        g.only_files.clone(),
                        t.shared
                            .storage_factory
                            .create_and_init(t.shared(), &metadata)?,
                        true,
                    ));
                    g.state = ManagedTorrentState::Initializing(initializing.clone());
                    t.state_change_notify.notify_waiters();

                    // Recurse.
                    _start(t, peer_rx, start_paused, session, Some(g), token)
                }
                ManagedTorrentState::None => bail!("bug: torrent is in empty state"),
            }
        }

        let session = self
            .shared
            .session
            .upgrade()
            .context("session is dead, cannot start torrent")?;
        let mut g = self.locked.write();
        g.paused = start_paused;
        let cancellation_token = session.cancellation_token().child_token();

        _start(
            self,
            peer_rx,
            start_paused,
            session,
            Some(g),
            cancellation_token,
        )
    }

    pub fn is_paused(&self) -> bool {
        self.locked.read().paused
    }

    /// Discard the piece map and hash the current files, retaining user intent.
    pub(crate) fn prepare_recheck(&self) -> anyhow::Result<bool> {
        let mut g = self.locked.write();
        if matches!(g.state, ManagedTorrentState::Initializing(_)) {
            bail!("Files are already being verified. Wait for verification to finish.");
        }
        let metadata = self
            .metadata
            .load_full()
            .context("metadata is unavailable")?;
        // Acquire storage before changing state so a failed open leaves the old
        // transfer intact. Live::pause takes its storage under the writer lock.
        let files = match &g.state {
            ManagedTorrentState::Live(live) => live.pause()?.files,
            ManagedTorrentState::Paused(paused) => paused.files.take()?,
            ManagedTorrentState::Error(_) => self
                .shared
                .storage_factory
                .create_and_init(self.shared(), &metadata)?,
            _ => bail!("torrent cannot be rechecked in its current state"),
        };
        g.state = ManagedTorrentState::Initializing(Arc::new(TorrentStateInitializing::new(
            self.shared.clone(),
            metadata,
            g.only_files.clone(),
            files,
            true,
        )));
        self.state_change_notify.notify_waiters();
        Ok(g.paused)
    }

    /// Pause the torrent if it's live.
    pub(crate) fn pause(&self) -> anyhow::Result<()> {
        let mut g = self.locked.write();
        *g.pending_peer_rx.lock() = None;
        match &g.state {
            ManagedTorrentState::Live(live) => {
                let paused = live.pause()?;
                g.state = ManagedTorrentState::Paused(paused);
                g.paused = true;
                self.state_change_notify.notify_waiters();
                Ok(())
            }
            ManagedTorrentState::Initializing(init) => {
                let init = init.clone();
                g.paused = true;
                init.request_pause();
                self.state_change_notify.notify_waiters();
                Ok(())
            }
            ManagedTorrentState::Paused(_) | ManagedTorrentState::Error(_) => {
                g.paused = true;
                Ok(())
            }
            ManagedTorrentState::None => bail!("bug: torrent is in empty state"),
        }
    }

    /// Get stats.
    pub fn stats(&self) -> TorrentStats {
        self.collect_stats(true)
    }

    /// Get aggregate stats without copying progress for every file.
    pub fn stats_summary(&self) -> TorrentStats {
        self.collect_stats(false)
    }

    fn collect_stats(&self, include_file_progress: bool) -> TorrentStats {
        use stats::TorrentStatsState as S;
        let mut resp = TorrentStats {
            total_bytes: self
                .metadata
                .load()
                .as_ref()
                .map(|r| r.info.lengths().total_length())
                .unwrap_or_default(),
            file_progress: Vec::new(),
            state: S::Error,
            error: None,
            progress_bytes: 0,
            uploaded_bytes: 0,
            finished: false,
            live: None,
        };

        {
            let g = self.locked.read();
            match &g.state {
                ManagedTorrentState::Initializing(i) => {
                    resp.state = S::Initializing { paused: g.paused };
                    resp.progress_bytes = i.checked_bytes.load(Ordering::Relaxed);
                }
                ManagedTorrentState::Paused(p) => {
                    resp.state = S::Paused;
                    let hns = p.hns();
                    resp.total_bytes = hns.total();
                    resp.progress_bytes = hns.progress();
                    resp.finished = hns.finished();
                    if include_file_progress {
                        resp.file_progress = p.chunk_tracker.per_file_have_bytes().to_owned();
                    }
                }
                ManagedTorrentState::Live(l) => {
                    resp.state = S::Live;
                    let live_stats = LiveStats::from(l.as_ref());
                    let live = l.lock_read("progress");
                    if let Ok(chunks) = live.get_chunks() {
                        let hns = chunks.get_hns();
                        resp.total_bytes = hns.total();
                        resp.progress_bytes = hns.progress();
                        resp.finished = hns.finished();
                        if include_file_progress {
                            resp.file_progress = chunks.per_file_have_bytes().to_owned();
                        }
                    } else {
                        resp.total_bytes = 0;
                    }
                    resp.uploaded_bytes = l.get_uploaded_bytes();
                    resp.live = Some(live_stats);
                }
                ManagedTorrentState::Error(e) => {
                    resp.state = S::Error;
                    resp.error = Some(format!("{e:?}"))
                }
                ManagedTorrentState::None => {
                    resp.state = S::Error;
                    resp.error = Some("bug: torrent in broken \"None\" state".to_string());
                }
            }
        }

        resp
    }

    #[inline(never)]
    pub fn wait_until_initialized(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        async move {
            // TODO: rewrite, this polling is horrible
            loop {
                let done = self.with_state(|s| match s {
                    ManagedTorrentState::Initializing(_) => Ok(false),
                    ManagedTorrentState::Error(e) => bail!("{:?}", e),
                    ManagedTorrentState::None => bail!("bug: torrent state is None"),
                    _ => Ok(true),
                })?;
                if done {
                    return Ok(());
                }
                let _ = timeout(
                    Duration::from_millis(100),
                    self.state_change_notify.notified(),
                )
                .await;
            }
        }
        .boxed()
    }

    #[inline(never)]
    pub fn wait_until_completed(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        async move {
            // TODO: rewrite, this polling is horrible
            let live = loop {
                let live = self.with_state(|s| match s {
                    ManagedTorrentState::Initializing(_) | ManagedTorrentState::Paused(_) => {
                        Ok(None)
                    }
                    ManagedTorrentState::Live(l) => Ok(Some(l.clone())),
                    ManagedTorrentState::Error(e) => bail!("{:?}", e),
                    ManagedTorrentState::None => bail!("bug: torrent state is None"),
                })?;
                if let Some(live) = live {
                    break live;
                }
                let _ = timeout(Duration::from_secs(1), self.state_change_notify.notified()).await;
            };

            live.wait_until_completed().await;
            Ok(())
        }
        .boxed()
    }

    // Returns true if needed to unpause torrent.
    // This is just implementation detail - it's easier to pause/unpause than to tinker with internals.
    pub(crate) fn update_only_files(&self, only_files: &HashSet<usize>) -> anyhow::Result<()> {
        let metadata = self.metadata.load();
        let metadata = metadata.as_ref().context("torrent is not resolved")?;
        let file_count = metadata.file_infos.len();
        for f in only_files.iter().copied() {
            if f >= file_count {
                anyhow::bail!("only_files contains invalid value {f}")
            }
        }

        // if live, need to update chunk tracker
        // - if already finished: need to pause, then unpause (to reopen files etc)
        // if paused, need to update chunk tracker

        let mut g = self.locked.write();
        match &mut g.state {
            ManagedTorrentState::Initializing(_) => bail!("can't update initializing torrent"),
            ManagedTorrentState::Error(_) => {}
            ManagedTorrentState::None => {}
            ManagedTorrentState::Paused(p) => {
                p.update_only_files(only_files)?;
            }
            ManagedTorrentState::Live(l) => {
                l.update_only_files(only_files)?;
            }
        };

        g.only_files = Some(only_files.iter().copied().collect());
        *self.shared.options.selected_files.write() = g.only_files.clone();
        Ok(())
    }
}

pub type ManagedTorrentHandle = Arc<ManagedTorrent>;

fn spawn_fatal_errors_receiver(
    state: &Arc<ManagedTorrent>,
    generation: Weak<TorrentStateLive>,
    rx: tokio::sync::oneshot::Receiver<anyhow::Error>,
    token: CancellationToken,
) {
    let span = state.shared.span.clone();
    let id = state.shared.id;
    let info_hash = state.shared.info_hash;
    let task_owner = state.shared.session.upgrade();
    let state = Arc::downgrade(state);
    let task = spawn_with_cancel::<&'static str>(
        debug_span!(parent: span, "fatal_errors_receiver"),
        "fatal_errors_receiver",
        token,
        async move {
            let e = match rx.await {
                Ok(e) => e,
                Err(_) => return Ok(()),
            };
            if let Some(state) = state.upgrade() {
                state.stop_with_error(e, &generation);
            } else {
                warn!(
                    ?id,
                    ?info_hash,
                    "tried to stop the torrent with error, but couldn't upgrade the arc"
                );
            }
            Ok(())
        },
    );
    if let Some(session) = task_owner {
        session.track_task(task);
    }
}

fn spawn_peer_adder(live: &Arc<TorrentStateLive>, mut peer_rx: TorrentPeerStream) {
    live.spawn(
        debug_span!(parent: live.torrent().span.clone(), "external_peer_adder"),
        format!("[{}]external_peer_adder", live.shared.id),
        {
            let live = live.clone();
            async move {
                let live = {
                    let weak = Arc::downgrade(&live);
                    drop(live);
                    weak
                };

                loop {
                    match timeout(Duration::from_secs(5), peer_rx.next()).await {
                        Ok(Some(peer)) => {
                            trace!(?peer, "received peer");
                            let live = match live.upgrade() {
                                Some(live) => live,
                                None => return Ok(()),
                            };
                            live.add_peer_with_info_hash(peer.addr, peer.info_hash)?;
                        }
                        Ok(None) => {
                            debug!("peer_rx closed, closing peer adder");
                            return Ok(());
                        }
                        // If timeout, check if the torrent is live.
                        Err(_) if live.strong_count() == 0 => {
                            debug!("timed out waiting for peers, torrent isn't live, closing peer adder");
                            return Ok(());
                        }
                        Err(_) => continue,
                    }
                }
            }
        },
    );
}
