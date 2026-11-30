pub mod adapter;
mod connection_settings;
mod network_policy;
pub use network_policy::{
    NetworkInterface, NetworkPolicy, PrivateProtection, network_interfaces, network_preferences,
    offline_private_protection, save_network_preferences,
};
mod diagnostics;
mod private_payloads;
mod state_backend;
mod statistics_retention;
pub use diagnostics::{PeerDetails, TorrentDetails, TrackerDetails};
pub use statistics_retention::{save_statistics_preferences, statistics_preferences};
mod file_operation;
mod layout_journal;
mod management;
mod model;
mod reannounce;
mod restore;
pub use reannounce::ReannounceSummary;
mod scheduling;
pub use scheduling::{ScheduleConfig, ScheduleRule};
pub mod storage;
mod storage_receipt;
pub mod v2;
use librqbit::{AddTorrent, AddTorrentOptions, Session, SessionOptions, SessionPersistenceConfig};
pub use model::*;
use std::{
    collections::HashMap,
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::RwLock;

pub const PROTOCOL_VERSION: u32 = 11;

/// Owns library state. The FFI host retains this lease until its runtime has stopped.
pub struct Engine {
    unavailable: Mutex<std::collections::BTreeMap<usize, restore::SavedTransfer>>,
    accounting: Mutex<diagnostics::Accounting>,
    statistics_warning: Mutex<Option<String>>,
    session: Arc<Session>,
    network_policy: NetworkPolicy,
    network_blocked: AtomicBool,
    active_peer_encryption: librqbit::EncryptionPolicy,
    connection_settings: Mutex<connection_settings::ConnectionSettings>,
    state: state_backend::StateBackend,
    download_directory: PathBuf,
    instance_id: String,
    operations: RwLock<()>,
    inspections: RwLock<()>,
    file_operation: Mutex<Option<Arc<file_operation::Control>>>,
    storage_recovery: Mutex<Option<StorageRecovery>>,
    resolving: Mutex<HashMap<String, tokio::sync::watch::Sender<bool>>>,
    stopping: AtomicBool,
    queue: Mutex<management::QueueConfig>,
    scheduling: Mutex<scheduling::Scheduling>,
    scheduling_warning: Mutex<Option<String>>,
}

struct EngineBootstrap {
    restore: Vec<restore::SavedTransfer>,
    state: state_backend::StateBackend,
    connection_settings: connection_settings::ConnectionSettings,
    accounting: diagnostics::Accounting,
    queue: management::QueueConfig,
    schedule: ScheduleConfig,
    alternative: scheduling::AlternativeLimits,
    limits: [u32; 2],
    storage_recovery: Option<StorageRecovery>,
}

struct SessionNetworking {
    discovery: bool,
    allow_local_network: bool,
    listen_port: u16,
}

fn session_options(
    network_policy: &NetworkPolicy,
    peer_encryption: librqbit::EncryptionPolicy,
    networking: SessionNetworking,
    startup_limits: [u32; 2],
    restore_queued: bool,
    persistence: Option<SessionPersistenceConfig>,
) -> SessionOptions {
    SessionOptions {
        block_local_network: !(networking.allow_local_network
            || network_policy.allow_local_network),
        bind_device_name: network_policy.interface.as_ref().map(|i| i.name.clone()),
        expected_bind_device_index: network_policy.interface.as_ref().map(|i| i.index),
        bound_dns_server: network_policy
            .dns_server
            .map(|ip| std::net::SocketAddr::new(ip, 53)),
        peer_encryption,
        restore_queued,
        defer_restore: persistence.is_some(),
        ratelimits: librqbit::limits::LimitsConfig {
            download_bps: NonZeroU32::new(startup_limits[0]),
            upload_bps: NonZeroU32::new(startup_limits[1]),
        },
        dht: if networking.discovery {
            Some(librqbit::DhtSessionConfig {
                persistence: None,
                ..Default::default()
            })
        } else {
            None
        },
        disable_local_service_discovery: true,
        fastresume: false, // Always recheck disk data in this preview; never trust stale piece maps.
        listen: Some(librqbit::ListenerOptions {
            mode: librqbit::ListenerMode::TcpAndUtp,
            listen_addr: (std::net::Ipv6Addr::UNSPECIFIED, networking.listen_port).into(),
            ..Default::default()
        }),
        persistence,
        client_name_and_version: Some(concat!("SeedHop/", env!("CARGO_PKG_VERSION")).into()),
        ..Default::default()
    }
}

impl Engine {
    pub async fn open(config: EngineConfig) -> Result<Arc<Self>> {
        Self::open_with_unavailable_folders(config, Vec::new()).await
    }

    pub async fn open_with_peer_encryption(
        config: EngineConfig,
        peer_encryption: librqbit::EncryptionPolicy,
    ) -> Result<Arc<Self>> {
        Self::open_with_policy_override(config, Some(peer_encryption), Vec::new()).await
    }

    pub async fn open_with_unavailable_folders(
        config: EngineConfig,
        folders: Vec<String>,
    ) -> Result<Arc<Self>> {
        Self::open_with_policy_override(config, None, folders).await
    }

    async fn open_with_policy_override(
        config: EngineConfig,
        override_policy: Option<librqbit::EncryptionPolicy>,
        unavailable_folders: Vec<String>,
    ) -> Result<Arc<Self>> {
        let dir = PathBuf::from(&config.state_directory);
        let lease = storage::LibraryLease::acquire(&dir)?;
        let mut connection_settings = connection_settings::ConnectionSettings::load(&dir)?;
        // Finish an explicitly requested statistics purge before restoring any
        // session work, even if the required network is currently unavailable.
        connection_settings.complete_statistics_clear(&dir)?;
        if connection_settings.network_policy_pending
            || (connection_settings.requires_network_policy()
                && !dir.join("network-policy.json").is_file())
        {
            return Err(CoreError::NetworkBlocked);
        }
        let network_policy = NetworkPolicy::load(&dir)?;
        network_policy.check_available()?;
        let peer_encryption = override_policy.unwrap_or(connection_settings.peer_encryption);
        let downloads = PathBuf::from(&config.download_directory);
        if !downloads.is_absolute() {
            return Err(CoreError::InvalidInput(
                "Choose an absolute download folder.".into(),
            ));
        }
        let session_dir = dir.join("session");
        storage::private_directory(&session_dir)?;
        // Preserve unreadable state in place. Never overwrite it with an empty session.
        let storage_recovery = tokio::task::spawn_blocking({
            let dir = dir.clone();
            move || layout_journal::recover(&dir)
        })
        .await
        .map_err(adapter::engine_error)?;
        let restore = restore::load(&session_dir, &unavailable_folders)?;
        let limits_path = dir.join("limits.json");
        let queue = management::QueueConfig::load(&dir)?;
        let accounting = diagnostics::Accounting::load(&dir)?;
        let schedule = ScheduleConfig::load(&dir)?;
        let alternative = scheduling::AlternativeLimits::load(&dir)?;
        let limits: [u32; 2] = if limits_path.exists() {
            serde_json::from_slice(&std::fs::read(limits_path).map_err(storage::io_error)?)
                .map_err(|e| CoreError::CorruptState(e.to_string()))?
        } else {
            [0, 0]
        };
        let startup_limits = if alternative.enabled {
            [alternative.download, alternative.upload]
        } else {
            limits
        };
        let options = session_options(
            &network_policy,
            peer_encryption,
            SessionNetworking {
                discovery: config.allow_network_discovery,
                allow_local_network: config.allow_local_network,
                listen_port: config.listen_port,
            },
            startup_limits,
            queue.max_active > 0 || schedule.enabled,
            Some(SessionPersistenceConfig::Json {
                folder: Some(session_dir),
            }),
        );
        Self::start_session(
            downloads,
            network_policy,
            peer_encryption,
            options,
            EngineBootstrap {
                restore,
                state: state_backend::StateBackend::Library {
                    directory: dir,
                    lease,
                },
                connection_settings,
                accounting,
                queue,
                schedule,
                alternative,
                limits,
                storage_recovery,
            },
        )
        .await
    }

    /// Core-only private backend. No state directory is accepted or created.
    /// The caller must hold authority for the download parent throughout the
    /// engine lifetime; native transient folder integration remains separate.
    pub async fn open_private(config: PrivateEngineConfig) -> Result<Arc<Self>> {
        config.network_policy.check_available()?;
        let downloads = PathBuf::from(config.download_directory);
        storage::validate_destination(&downloads, &[])?;
        let payloads = private_payloads::PrivatePayloads::new(&downloads)?;
        let mut connection_settings = connection_settings::ConnectionSettings::default();
        connection_settings.peer_encryption = config.peer_encryption;
        let options = session_options(
            &config.network_policy,
            config.peer_encryption,
            SessionNetworking {
                discovery: config.allow_network_discovery,
                allow_local_network: false,
                listen_port: 0,
            },
            [0, 0],
            false,
            None,
        );
        Self::start_session(
            downloads,
            config.network_policy,
            config.peer_encryption,
            options,
            EngineBootstrap {
                restore: Vec::new(),
                state: state_backend::StateBackend::Memory { payloads },
                connection_settings,
                accounting: diagnostics::Accounting::memory_only(),
                queue: management::QueueConfig::default(),
                schedule: ScheduleConfig::default(),
                alternative: scheduling::AlternativeLimits::default(),
                limits: [0, 0],
                storage_recovery: None,
            },
        )
        .await
    }

    async fn start_session(
        downloads: PathBuf,
        network_policy: NetworkPolicy,
        peer_encryption: librqbit::EncryptionPolicy,
        options: SessionOptions,
        bootstrap: EngineBootstrap,
    ) -> Result<Arc<Self>> {
        let EngineBootstrap {
            restore,
            state,
            connection_settings,
            accounting,
            queue,
            schedule,
            alternative,
            limits,
            storage_recovery,
        } = bootstrap;

        network_policy.check_available()?;
        let session = Session::new_with_opts(downloads.clone(), options)
            .await
            .map_err(|error| {
                if network_policy.interface.is_some() {
                    CoreError::NetworkBlocked
                } else {
                    adapter::engine_error(error)
                }
            })?;
        let engine = Arc::new(Self {
            unavailable: Mutex::new(Default::default()),
            accounting: Mutex::new(accounting),
            statistics_warning: Mutex::new(None),
            session,
            network_policy,
            network_blocked: AtomicBool::new(false),
            active_peer_encryption: peer_encryption,
            connection_settings: Mutex::new(connection_settings),
            state,
            download_directory: downloads,
            instance_id: uuid::Uuid::new_v4().to_string(),
            operations: RwLock::new(()),
            inspections: RwLock::new(()),
            file_operation: Mutex::new(None),
            storage_recovery: Mutex::new(storage_recovery),
            resolving: Mutex::new(HashMap::new()),
            stopping: AtomicBool::new(false),
            queue: Mutex::new(queue),
            scheduling_warning: Mutex::new(None),
            scheduling: Mutex::new(scheduling::Scheduling {
                config: schedule,
                alternative,
                normal_limits: limits,
                active: None,
            }),
        });
        for mut saved in restore {
            let result = match saved.error.take() {
                Some(reason) => Err(CoreError::Storage(reason)),
                None => engine.restore_entry(&saved).await,
            };
            if let Err(error) = result {
                saved.error = Some(error.to_string());
                engine
                    .unavailable
                    .lock()
                    .unwrap()
                    .insert(saved.number, saved);
            }
        }
        engine.reconcile_schedule();
        let scheduling_enabled = engine.scheduling.lock().unwrap().config.enabled;
        if scheduling_enabled {
            // Restored transfers remain queued on failure. Keep the lease and
            // expose a retryable warning instead of abandoning a live session.
            let _ = engine.apply_scheduling().await;
        } else {
            let _ = engine.reconcile_queue().await;
        }
        let weak = Arc::downgrade(&engine);
        tokio::spawn(async move {
            let mut next_activity_expiry = tokio::time::Instant::now();
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                let Some(engine) = weak.upgrade() else { break };
                if engine.stopping.load(Ordering::SeqCst) {
                    break;
                }
                // Local history must expire even after protected networking
                // blocks the engine. This does not alter transfer lifecycle.
                let current = tokio::time::Instant::now();
                if current >= next_activity_expiry {
                    engine.expire_activity();
                    next_activity_expiry = current + Duration::from_secs(30);
                }
                if engine.network_policy.check_available().is_err() {
                    engine.network_blocked.store(true, Ordering::SeqCst);
                    engine.session.cancellation_token().cancel();
                }
                if engine.network_blocked.load(Ordering::SeqCst) {
                    continue;
                }
                // File changes and shutdown retain their exclusive operation
                // boundary. Metadata lookups have a separate drain barrier.
                let _operation = engine.operations.read().await;
                if engine.ready().is_err() {
                    continue;
                }
                // Retry failed persistence on the next tick. Commands still
                // report their own persistence errors directly to the caller.
                let _ = engine.apply_scheduling().await;
                engine.sample_accounting();
                let saved = engine.checkpoint_accounting(false);
                *engine.statistics_warning.lock().unwrap() = saved.err().map(|_| "Transfer statistics could not be saved. Check space and access to the library folder. Totals remain in memory until saving succeeds.".into());
            }
        });
        Ok(engine)
    }

    fn ready(&self) -> Result<()> {
        if self.network_blocked.load(Ordering::SeqCst) {
            return Err(CoreError::NetworkBlocked);
        }
        if self.stopping.load(Ordering::SeqCst) {
            Err(CoreError::Stopping)
        } else {
            Ok(())
        }
    }

    pub fn snapshot(&self) -> Result<Snapshot> {
        if self.stopping.load(Ordering::SeqCst) {
            return Err(CoreError::Stopping);
        }
        self.sample_accounting();
        let mut torrents = self.session.with_torrents(|ts| {
            ts.map(|(_, t)| {
                let mut record = adapter::record(t);
                record.can_reannounce = self.session.tracker_controls(t).iter().any(|c| {
                    let state = c.snapshot();
                    !state.pending && !state.in_flight && !state.closed
                });
                record
            })
            .collect::<Vec<_>>()
        });
        torrents.extend(
            self.unavailable
                .lock()
                .unwrap()
                .values()
                .map(restore::SavedTransfer::record),
        );
        torrents.sort_by_cached_key(|a| a.name.to_lowercase());
        let accounting = self.accounting.lock().unwrap();
        let queue = self.queue.lock().unwrap();
        let positions: HashMap<_, _> = queue
            .order
            .iter()
            .enumerate()
            .rev()
            .map(|(i, id)| (id.as_str(), i as u32 + 1))
            .collect();
        for torrent in &mut torrents {
            torrent.force_started = queue.force_started.contains(&torrent.id);
            if let Some(totals) = accounting.entries.get(&torrent.id) {
                torrent.network_downloaded_bytes = totals.downloaded;
                torrent.network_uploaded_bytes = totals.uploaded;
                torrent.added_at = totals.added;
                torrent.completed_at = totals.completed;
            }
            torrent.queue_position = positions.get(torrent.id.as_str()).copied().unwrap_or(0);
        }
        drop(accounting);
        let scheduling = self.scheduling.lock().unwrap();
        if scheduling
            .active
            .is_some_and(|i| scheduling.config.rules[i].suspend)
        {
            for torrent in &mut torrents {
                if torrent.state == "queued" {
                    torrent.state = "scheduled".into();
                }
            }
        }
        Ok(Snapshot {
            schedule: scheduling.config.clone(),
            scheduling_warning: self.scheduling_warning.lock().unwrap().clone(),
            schedule_active: scheduling.active.is_some(),
            normal_download_limit: scheduling.normal_limits[0],
            normal_upload_limit: scheduling.normal_limits[1],
            alternative_download_limit: scheduling.alternative.download,
            alternative_upload_limit: scheduling.alternative.upload,
            alternative_limits_enabled: scheduling.alternative.enabled,
            network_blocked: self.network_blocked.load(Ordering::SeqCst),
            network_interface: self
                .network_policy
                .interface
                .as_ref()
                .map(|i| i.name.clone()),
            peer_encryption: connection_settings::name(self.active_peer_encryption).into(),
            saved_peer_encryption: connection_settings::name(
                self.connection_settings.lock().unwrap().peer_encryption,
            )
            .into(),
            statistics_warning: self.statistics_warning.lock().unwrap().clone(),
            protocol_version: PROTOCOL_VERSION,
            engine_version: "librqbit 9.0.1 + SeedHop patches".into(),
            instance_id: self.instance_id.clone(),
            listen_port: self.session.listen_addr().map(|a| a.port()).unwrap_or(0),
            download_limit: self
                .session
                .ratelimits
                .get_download_bps()
                .map(|v| v.get())
                .unwrap_or(0),
            upload_limit: self
                .session
                .ratelimits
                .get_upload_bps()
                .map(|v| v.get())
                .unwrap_or(0),
            torrents,
            max_active_downloads: queue.max_active,
            file_operation: self
                .file_operation
                .lock()
                .unwrap()
                .as_ref()
                .map(|operation| operation.snapshot()),
            storage_recovery: self.storage_recovery.lock().unwrap().clone(),
        })
    }

    pub async fn inspect(
        &self,
        request_id: String,
        magnet: Option<String>,
        bytes: Vec<u8>,
    ) -> Result<TorrentPreview> {
        let _inspection = self.inspections.read().await;
        self.ready()?;
        if magnet.is_none() {
            return adapter::preview(bytes);
        }
        let magnet = magnet.unwrap_or_default();
        let parsed = url::Url::parse(&magnet).map_err(|_| CoreError::Validation {
            code: "input.paste_a_valid_magnet_link",
            message: "Paste a valid magnet link.".into(),
        })?;
        if parsed.scheme() != "magnet" {
            return Err(CoreError::Validation {
                code: "input.this_preview_accepts_magnet_links_or_torrent_files",
                message: "This preview accepts magnet links or .torrent files.".into(),
            });
        }
        if !parsed.query_pairs().any(|(k, v)| {
            k == "xt" && (v.starts_with("urn:btih:") || v.starts_with("urn:btmh:1220"))
        }) {
            return Err(CoreError::Unsupported);
        }
        let (cancel, mut receiver) = tokio::sync::watch::channel(false);
        {
            let mut resolving = self.resolving.lock().unwrap();
            // Recheck under the registration lock so a lookup cannot miss a
            // concurrent shutdown or network protection change.
            self.ready()?;
            match resolving.entry(request_id.clone()) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(cancel);
                }
                std::collections::hash_map::Entry::Occupied(_) => {
                    return Err(CoreError::Validation {
                        code: "input.this_request_is_already_resolving",
                        message: "This request is already resolving.".into(),
                    });
                }
            }
        }
        let result = tokio::select! {
            _ = receiver.changed() => Err(CoreError::Cancelled),
            response = tokio::time::timeout(Duration::from_secs(120), self.session.add_torrent(AddTorrent::from_url(magnet), Some(AddTorrentOptions { list_only: true, ..Default::default() }))) => {
                match response {
                    Ok(Ok(librqbit::AddTorrentResponse::ListOnly(list))) => adapter::preview(list.torrent_bytes.to_vec()),
                    Ok(Ok(_)) => Err(CoreError::Validation { code: "input.this_torrent_is_already_in_your_library", message: "This torrent is already in your library.".into() }),
                    Ok(Err(error)) => Err(adapter::engine_error(error)),
                    Err(_) => Err(CoreError::Engine("No peers supplied metadata within two minutes. Check the link and connection, then retry.".into())),
                }
            }
        };
        self.resolving.lock().unwrap().remove(&request_id);
        result
    }

    pub fn cancel(&self, request_id: &str) {
        if let Some(sender) = self.resolving.lock().unwrap().get(request_id) {
            let _ = sender.send(true);
        }
    }

    async fn drain_inspections(&self) {
        for cancel in self.resolving.lock().unwrap().values() {
            let _ = cancel.send(true);
        }
        // The stopping or network-blocked latch prevents new lookups.
        let _drained = self.inspections.write().await;
    }

    pub async fn add(
        &self,
        bytes: Vec<u8>,
        destination: String,
        selected: Vec<u32>,
        paused: bool,
        reuse: bool,
    ) -> Result<String> {
        self.add_with_options(
            bytes,
            destination,
            selected,
            TorrentAddOptions {
                paused,
                reuse,
                ..Default::default()
            },
        )
        .await
    }

    /// Native imports treat the chosen destination as a parent folder. Existing
    /// library entries and explicit engine destinations retain their saved layout.
    pub async fn import_with_options(
        &self,
        bytes: Vec<u8>,
        destination: String,
        selected: Vec<u32>,
        options: TorrentAddOptions,
    ) -> Result<String> {
        self.add_prepared(bytes, destination, selected, options, !self.is_private())
            .await
    }

    pub async fn add_with_options(
        &self,
        bytes: Vec<u8>,
        destination: String,
        selected: Vec<u32>,
        options: TorrentAddOptions,
    ) -> Result<String> {
        self.add_prepared(bytes, destination, selected, options, false)
            .await
    }

    async fn add_prepared(
        &self,
        bytes: Vec<u8>,
        destination: String,
        selected: Vec<u32>,
        options: TorrentAddOptions,
        create_import_subfolder: bool,
    ) -> Result<String> {
        let _operation = self.operations.write().await;
        self.ready()?;
        let TorrentAddOptions {
            paused,
            reuse,
            add_to_top,
            sequential,
            first_last_pieces,
        } = options;
        if self.is_private() && reuse {
            return Err(CoreError::InvalidInput(
                "Private transfers cannot adopt existing files.".into(),
            ));
        }
        let metadata = adapter::preview(bytes.clone())?;
        if self.handle(&metadata.id).is_ok() || self.unavailable_transfer(&metadata.id).is_some() {
            return Err(CoreError::Validation {
                code: "input.this_torrent_is_already_in_your_library",
                message: "This torrent is already in your library.".into(),
            });
        }
        if selected.is_empty() || selected.iter().any(|i| *i as usize >= metadata.files.len()) {
            return Err(CoreError::Validation {
                code: "input.select_at_least_one_file_to_download",
                message: "Select at least one file to download.".into(),
            });
        }
        let mut created_root: Option<(PathBuf, storage_receipt::FileIdentity)> = None;
        let (root, storage_factory) = if let Some(payloads) = self.state.payloads() {
            let (root, factory) = payloads.prepare(Path::new(&destination), &metadata.id)?;
            (root, Some(factory))
        } else if create_import_subfolder {
            let parent = PathBuf::from(&destination)
                .canonicalize()
                .map_err(storage::io_error)?;
            let folder = adapter::import_folder_name(&metadata.name, &metadata.id);
            storage::validate_destination(&parent, std::slice::from_ref(&folder))?;
            let candidate = parent.join(&folder);
            match std::fs::create_dir(&candidate) {
                Ok(()) => {
                    let canonical = candidate.canonicalize().map_err(storage::io_error)?;
                    let identity = storage_receipt::directory_identity(&canonical)?;
                    created_root = Some((canonical.clone(), identity));
                    (canonical, None)
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if !candidate.is_dir() {
                        return Err(CoreError::Storage(format!(
                            "A file already exists at {}. Choose another folder.",
                            candidate.display()
                        )));
                    }
                    (candidate.canonicalize().map_err(storage::io_error)?, None)
                }
                Err(error) => return Err(storage::io_error(error)),
            }
        } else {
            (
                PathBuf::from(destination)
                    .canonicalize()
                    .map_err(storage::io_error)?,
                None,
            )
        };

        let rollback_created_root = |created: &Option<(PathBuf, storage_receipt::FileIdentity)>| {
            if let Some((dir, identity)) = created {
                let marker = uuid::Uuid::new_v4().to_string();
                let _ = storage_receipt::remove_owned_directory(dir, identity, &marker);
            }
        };

        // Force one explicit root so preflight validation matches the engine's actual paths.
        if let Err(error) = storage::validate_destination(
            &root,
            &metadata
                .files
                .iter()
                .map(|f| f.name.clone())
                .collect::<Vec<_>>(),
        ) {
            rollback_created_root(&created_root);
            return Err(error);
        }
        if !reuse
            && selected
                .iter()
                .any(|&index| root.join(&metadata.files[index as usize].name).exists())
        {
            rollback_created_root(&created_root);
            return Err(CoreError::Validation {
                code: "input.files_already_exist_here_enable_verification_of_existing",
                message: "Files already exist here. Enable verification of existing files or choose another folder.".into(),
            });
        }

        let prior_queue = self.queue.lock().unwrap().clone();
        let queued = prior_queue.max_active > 0 || self.schedule_suspended();
        let mut accounting_added = false;
        let mut queue_mutated = false;

        let attempt: Result<()> = (|| {
            if let Some(state_dir) = self.state.root()
                && let Some((dir, identity)) = &created_root
            {
                storage_receipt::OwnershipStore::record_root(
                    state_dir,
                    &metadata.id,
                    dir.clone(),
                    identity.clone(),
                )?;
            }
            // Commit accounting and admission order before membership so a pre-add failure
            // cannot report an unsuccessful Add after the torrent has already been added.
            self.accounting
                .lock()
                .unwrap()
                .new_transfer(metadata.id.clone());
            accounting_added = true;
            self.checkpoint_accounting(true)?;
            self.save_force_started(&metadata.id, false)?;
            queue_mutated = true;
            if add_to_top {
                self.prepare_top_of_queue(&metadata.id)?;
            }
            Ok(())
        })();
        if let Err(error) = attempt {
            if accounting_added {
                self.accounting.lock().unwrap().entries.remove(&metadata.id);
                let _ = self.checkpoint_accounting(true);
            }
            if queue_mutated {
                let _ = self.save_queue(prior_queue);
            }
            if let Some(state_dir) = self.state.root() {
                let _ = storage_receipt::OwnershipStore::remove_transfer(state_dir, &metadata.id);
            }
            rollback_created_root(&created_root);
            return Err(error);
        }

        let add_result = self
            .session
            .add_torrent(
                AddTorrent::TorrentFileBytes(bytes.into()),
                Some(AddTorrentOptions {
                    output_folder: Some(root.to_string_lossy().into()),
                    only_files: Some(selected.into_iter().map(|i| i as usize).collect()),
                    paused,
                    queued,
                    sequential,
                    first_last_pieces,
                    overwrite: reuse,
                    storage_factory,
                    ..Default::default()
                }),
            )
            .await
            .map_err(adapter::engine_error);

        if let Err(error) = add_result {
            self.accounting.lock().unwrap().entries.remove(&metadata.id);
            let _ = self.checkpoint_accounting(true);
            let _ = self.save_queue(prior_queue);
            if let Some(state_dir) = self.state.root() {
                let _ = storage_receipt::OwnershipStore::remove_transfer(state_dir, &metadata.id);
            }
            rollback_created_root(&created_root);
            return Err(error);
        }
        if let Some(state_dir) = self.state.root()
            && let Ok(handle) = self.handle(&metadata.id)
        {
            let opened = handle.opened_file_identities();
            let _ = storage_receipt::OwnershipStore::record_opened_files(
                state_dir,
                &metadata.id,
                &opened,
                false,
            );
        }
        let _ = self.reconcile_queue().await;
        self.sample_accounting();
        Ok(metadata.id)
    }

    fn handle(&self, id: &str) -> Result<Arc<librqbit::ManagedTorrent>> {
        self.session
            .with_torrents(|torrents| {
                for (_, torrent) in torrents {
                    if adapter::torrent_id(torrent) == id {
                        return Some(torrent.clone());
                    }
                }
                None
            })
            .ok_or_else(|| CoreError::Validation {
                code: "input.this_torrent_is_no_longer_in_the_library",
                message: "This torrent is no longer in the library.".into(),
            })
    }

    pub async fn set_paused(&self, id: String, paused: bool) -> Result<()> {
        let _operation = self.operations.write().await;
        if !paused || !self.network_blocked.load(Ordering::SeqCst) {
            self.ready()?;
        }
        if self.stopping.load(Ordering::SeqCst) {
            return Err(CoreError::Stopping);
        }
        let handle = match self.handle(&id) {
            Ok(handle) => handle,
            Err(error) => {
                if let Some(saved) = self.unavailable_transfer(&id) {
                    if !paused {
                        return Err(CoreError::Storage(saved.error.unwrap_or_else(|| {
                            "This transfer is unavailable. Restore access and retry.".into()
                        })));
                    }
                    return Ok(());
                }
                return Err(error);
            }
        };
        if !paused {
            self.validate_resume_destination(&handle)?;
        }
        self.save_force_started(&id, false)?;
        self.apply_pause_intent(&handle, paused).await?;
        if self.network_blocked.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.reconcile_queue().await
    }

    fn validate_resume_destination(&self, handle: &Arc<librqbit::ManagedTorrent>) -> Result<()> {
        if self
            .storage_recovery
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|notice| {
                notice.torrent_id == adapter::torrent_id(handle) || notice.torrent_id.is_empty()
            })
        {
            return Err(CoreError::Storage(
                "Resolve the retained-file cleanup before resuming this transfer.".into(),
            ));
        }
        let record = adapter::record(handle);
        let root = Path::new(&record.destination);
        if let Some(payloads) = self.state.payloads() {
            payloads.validate(&record.id, root)?;
        }
        if !root.is_dir() {
            return Err(CoreError::Storage(format!(
                "The saved destination is unavailable: {}. Reconnect the drive and retry.",
                record.destination
            )));
        }
        storage::validate_destination(
            root,
            &record
                .files
                .iter()
                .map(|file| file.name.clone())
                .collect::<Vec<_>>(),
        )?;
        Ok(())
    }

    async fn apply_pause_intent(
        &self,
        handle: &Arc<librqbit::ManagedTorrent>,
        paused: bool,
    ) -> Result<()> {
        let record = adapter::record(handle);
        // A fatal storage error retains the previous running intent. Resume must
        // restart and recheck it even when that intent already says "running".
        let retry_error = !paused && record.state == "error";
        if paused == handle.is_paused() && !retry_error {
            return self
                .session
                .try_update_persistence_metadata(handle)
                .await
                .map_err(adapter::engine_error);
        }
        if paused {
            self.session.pause(handle).await
        } else {
            let queued = self.queue.lock().unwrap().max_active > 0 || self.schedule_suspended();
            if queued {
                self.session
                    .set_queued(handle, true)
                    .await
                    .map_err(adapter::engine_error)?;
            }
            self.session.unpause(handle).await
        }
        .map_err(adapter::engine_error)?;
        Ok(())
    }

    pub async fn select_files(&self, id: String, indices: Vec<u32>) -> Result<()> {
        self.state.require_library()?;
        let _operation = self.operations.write().await;
        self.ready()?;
        let handle = self.handle(&id)?;
        let count = adapter::record(&handle).files.len();
        if indices.is_empty() || indices.iter().any(|i| *i as usize >= count) {
            return Err(CoreError::Validation {
                code: "input.select_valid_files",
                message: "Select valid files.".into(),
            });
        }
        self.session
            .update_only_files(&handle, &indices.into_iter().map(|i| i as usize).collect())
            .await
            .map_err(adapter::engine_error)?;
        if let Some(state_dir) = self.state.root() {
            let opened = handle.opened_file_identities();
            let _ =
                storage_receipt::OwnershipStore::record_opened_files(state_dir, &id, &opened, true);
        }
        Ok(())
    }

    pub async fn force_recheck(&self, id: String) -> Result<()> {
        let _operation = self.operations.write().await;
        self.ready()?;
        let handle = self.handle(&id)?;
        self.validate_recheck_destination(&handle)?;
        self.session
            .force_recheck(&handle)
            .await
            .map_err(adapter::engine_error)
    }

    /// Retrying an error retains pause intent and re-enters queue admission.
    /// A delayed retry for a transfer that has recovered is a harmless no-op.
    pub async fn retry_transfer(&self, id: String) -> Result<()> {
        let _operation = self.operations.write().await;
        self.ready()?;
        if let Some(saved) = self.unavailable_transfer(&id) {
            if let Err(error) = self.restore_entry(&saved).await {
                if let Some(row) = self.unavailable.lock().unwrap().get_mut(&saved.number) {
                    row.error = Some(error.to_string());
                }
                return Err(error);
            }
            self.unavailable.lock().unwrap().remove(&saved.number);
            return self.reconcile_queue().await;
        }
        let handle = self.handle(&id)?;
        if !matches!(
            handle.stats_summary().state,
            librqbit::TorrentStatsState::Error
        ) {
            return Ok(());
        }
        if self
            .storage_recovery
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|notice| notice.torrent_id == id || notice.torrent_id.is_empty())
        {
            return Err(CoreError::Storage(
                "Resolve the retained-file cleanup before retrying this transfer.".into(),
            ));
        }
        self.validate_recheck_destination(&handle)?;
        if !handle.is_paused() && self.queue.lock().unwrap().max_active > 0 {
            self.session
                .set_queued(&handle, true)
                .await
                .map_err(adapter::engine_error)?;
        }
        self.session
            .force_recheck(&handle)
            .await
            .map_err(adapter::engine_error)?;
        self.reconcile_queue().await
    }

    fn validate_recheck_destination(&self, handle: &Arc<librqbit::ManagedTorrent>) -> Result<()> {
        let record = adapter::record(handle);
        let root = Path::new(&record.destination);
        if let Some(payloads) = self.state.payloads() {
            payloads.validate(&record.id, root)?;
        }
        if !root.is_dir() {
            return Err(CoreError::Storage(format!(
                "The saved destination is unavailable: {}. Reconnect the drive and retry.",
                record.destination
            )));
        }
        storage::validate_destination(
            root,
            &record
                .files
                .iter()
                .map(|f| f.name.clone())
                .collect::<Vec<_>>(),
        )?;
        Ok(())
    }

    pub async fn remove(&self, id: String, delete_files: bool) -> Result<()> {
        if delete_files {
            self.state.require_library()?;
        }
        let _operation = self.operations.write().await;
        self.ready()?;
        if self
            .storage_recovery
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|notice| {
                notice.torrent_id == id || (delete_files && notice.torrent_id.is_empty())
            })
        {
            return Err(CoreError::Storage(
                "Resolve this transfer's pending file cleanup before removing it.".into(),
            ));
        }

        if !delete_files {
            if let Some(saved) = self.unavailable_transfer(&id) {
                self.session
                    .forget_saved(saved.number)
                    .await
                    .map_err(adapter::engine_error)?;
                self.unavailable.lock().unwrap().remove(&saved.number);
                self.accounting.lock().unwrap().entries.remove(&id);
                if let Some(state_dir) = self.state.root() {
                    let _ = storage_receipt::OwnershipStore::remove_transfer(state_dir, &id);
                }
                self.reconcile_queue().await?;
                let saved_stats = self.checkpoint_accounting(true);
                *self.statistics_warning.lock().unwrap() = saved_stats.err().map(|_| "Transfer statistics could not be saved. Check space and access to the library folder. Totals remain in memory until saving succeeds.".into());
                return Ok(());
            }
            let handle = self.handle(&id)?;
            self.session
                .delete(librqbit::api::TorrentIdOrHash::Id(handle.id()), false)
                .await
                .map_err(adapter::engine_error)?;
            self.accounting.lock().unwrap().entries.remove(&id);
            if let Some(payloads) = self.state.payloads() {
                payloads.forget(&id);
            }
            if let Some(state_dir) = self.state.root() {
                let _ = storage_receipt::OwnershipStore::remove_transfer(state_dir, &id);
            }
            self.reconcile_queue().await?;
            let saved = self.checkpoint_accounting(true);
            *self.statistics_warning.lock().unwrap() = saved.err().map(|_| "Transfer statistics could not be saved. Check space and access to the library folder. Totals remain in memory until saving succeeds.".into());
            return Ok(());
        }

        if self.unavailable_transfer(&id).is_some() {
            return Err(CoreError::Storage(
                "Files cannot be deleted while this transfer's destination is unavailable. Reconnect and retry, or remove without deleting files.".into(),
            ));
        }
        let state_dir = self.state.require_library()?.to_path_buf();
        let handle = self.handle(&id)?;
        let record = adapter::record(&handle);
        let root_path = PathBuf::from(&record.destination);
        let relative_names: Vec<String> = record.files.iter().map(|f| f.name.clone()).collect();
        storage::validate_destination(&root_path, &relative_names)?;
        let canonical_root = root_path.canonicalize().map_err(storage::io_error)?;

        let ownership = storage_receipt::OwnershipStore::load(&state_dir)?;
        let mut claimed_paths = std::collections::HashSet::<PathBuf>::new();
        let mut claimed_identities =
            std::collections::HashSet::<storage_receipt::FileIdentity>::new();
        let mut other_roots = std::collections::HashSet::<PathBuf>::new();

        let other_handles = self.session.with_torrents(|torrents| {
            torrents
                .filter_map(|(_, other)| {
                    let other_id = adapter::torrent_id(other);
                    (other_id != id).then(|| (other_id, other.clone()))
                })
                .collect::<Vec<_>>()
        });
        for (other_id, other) in other_handles {
            let other_record = adapter::record(&other);
            let other_raw = PathBuf::from(&other_record.destination);
            let other_canon = other_raw.canonicalize().unwrap_or(other_raw);
            other_roots.insert(other_canon.clone());
            for file in &other_record.files {
                claimed_paths.insert(other_canon.join(&file.name));
                if let Ok(Some(opened)) = storage_receipt::open_relative(&other_canon, &file.name)
                    && let Ok(stamp) = storage_receipt::FileStamp::read(&opened)
                {
                    claimed_identities.insert(stamp.identity);
                }
            }
            for (_, identity) in other.opened_file_identities() {
                claimed_identities.insert(storage_receipt::FileIdentity::from_tuple(identity));
            }
            if let Some(owned) = ownership.transfers.get(&other_id) {
                for identity in owned.files.values() {
                    claimed_identities.insert(identity.clone());
                }
            }
        }
        for saved in self.unavailable.lock().unwrap().values() {
            if saved.id == id {
                continue;
            }
            let other_raw =
                PathBuf::from(saved.saved["output_folder"].as_str().unwrap_or_default());
            let other_canon = other_raw.canonicalize().unwrap_or(other_raw);
            other_roots.insert(other_canon.clone());
            if let Some(owned) = ownership.transfers.get(&saved.id) {
                for (rel, identity) in &owned.files {
                    claimed_paths.insert(other_canon.join(rel));
                    claimed_identities.insert(identity.clone());
                }
            }
        }

        let live_opened: HashMap<String, storage_receipt::FileIdentity> = handle
            .opened_file_identities()
            .into_iter()
            .map(|(rel, ident)| {
                (
                    rel.to_string_lossy().into_owned(),
                    storage_receipt::FileIdentity::from_tuple(ident),
                )
            })
            .collect();
        let persisted_transfer = ownership.transfers.get(&id);
        let mut candidate_names = std::collections::BTreeSet::<String>::new();
        for name in &relative_names {
            candidate_names.insert(name.clone());
        }
        for name in live_opened.keys() {
            candidate_names.insert(name.clone());
        }
        if let Some(owned) = persisted_transfer {
            for name in owned.files.keys() {
                candidate_names.insert(name.clone());
            }
        }

        let mut files_to_remove = Vec::new();
        for rel in candidate_names {
            let full = canonical_root.join(&rel);
            if claimed_paths.contains(&full) {
                continue;
            }
            if storage_receipt::open_relative(&canonical_root, &rel)?.is_none() {
                continue;
            }
            let expected = persisted_transfer
                .and_then(|owned| owned.files.get(&rel))
                .or_else(|| live_opened.get(&rel))
                .cloned();
            let Some(expected) = expected else {
                continue;
            };
            if claimed_identities.contains(&expected) {
                continue;
            }
            files_to_remove.push((rel, expected));
        }

        let owned_root = persisted_transfer
            .and_then(|owned| owned.owned_root.as_ref())
            .filter(|root| {
                root.path == canonical_root
                    && root.path != self.download_directory
                    && !other_roots.iter().any(|other| {
                        other.starts_with(&canonical_root) || canonical_root.starts_with(other)
                    })
            })
            .map(|root| root.identity.clone());

        let info_hash = handle.info_hash().as_string();
        handle.quiesce().map_err(adapter::engine_error)?;
        if let Err(error) = layout_journal::begin_removal(
            &state_dir,
            &id,
            &info_hash,
            &canonical_root,
            files_to_remove,
            owned_root,
        ) {
            let _ = self.session.set_queued(&handle, handle.is_queued()).await;
            return Err(error);
        }

        if let Err(error) = self
            .session
            .delete(librqbit::api::TorrentIdOrHash::Id(handle.id()), false)
            .await
        {
            let state_clone = state_dir.clone();
            let _ =
                tokio::task::spawn_blocking(move || layout_journal::recover(&state_clone)).await;
            let _ = self.session.set_queued(&handle, handle.is_queued()).await;
            return Err(adapter::engine_error(error));
        }

        self.accounting.lock().unwrap().entries.remove(&id);
        let _ = storage_receipt::OwnershipStore::remove_transfer(&state_dir, &id);
        self.reconcile_queue().await?;
        let saved = self.checkpoint_accounting(true);
        *self.statistics_warning.lock().unwrap() = saved.err().map(|_| "Transfer statistics could not be saved. Check space and access to the library folder. Totals remain in memory until saving succeeds.".into());

        let state_clone = state_dir.clone();
        let recovery = tokio::task::spawn_blocking(move || layout_journal::recover(&state_clone))
            .await
            .map_err(adapter::engine_error)?;
        *self.storage_recovery.lock().unwrap() = recovery;
        Ok(())
    }

    pub async fn set_limits(&self, down: u32, up: u32) -> Result<()> {
        let _operation = self.operations.write().await;
        self.ready()?;
        let value = serde_json::to_vec(&[down, up]).map_err(adapter::engine_error)?;
        if let Some(root) = self.state.root() {
            storage::atomic_write(&root.join("limits.json"), &value)?;
        }
        self.scheduling.lock().unwrap().normal_limits = [down, up];
        self.reconcile_schedule();
        Ok(())
    }

    pub async fn shutdown(&self) -> Result<()> {
        self.stopping.store(true, Ordering::SeqCst);
        self.drain_inspections().await;
        let _operation = self.operations.write().await;
        self.session
            .stop_and_wait()
            .await
            .map_err(adapter::engine_error)?;
        self.sample_accounting();
        if let Some(root) = self.state.root()
            && diagnostics::Accounting::checkpoint_on_shutdown(&self.accounting, root).is_err()
        {
            // Transfer state is already drained. Leave the last saved totals
            // intact and let the host finish releasing its runtime and lease.
            eprintln!("SeedHop: could not save transfer statistics during shutdown.");
        }
        Ok(())
    }

    /// A memory-only engine owns no persistent library lease.
    pub fn retain_lease(&self) -> Option<&storage::LibraryLease> {
        self.state.lease()
    }

    pub fn is_private(&self) -> bool {
        self.state.root().is_none()
    }

    fn checkpoint_accounting(&self, force: bool) -> Result<()> {
        if let Some(root) = self.state.root() {
            diagnostics::Accounting::checkpoint(&self.accounting, root, force)
        } else {
            Ok(())
        }
    }
}
