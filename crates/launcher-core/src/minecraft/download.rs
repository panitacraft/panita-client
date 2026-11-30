//! Bounded public-artifact transport and private, verified shared cache.
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use private_fs::PrivateDir;
use sha1::{Digest, Sha1};
use tokio::sync::Notify;

use super::{Artifact, invalid, official_url, safe_path};
use crate::{
    error::{CoreError, ErrorCode},
    paths::AppPaths,
    storage::map_private_error,
};

pub(crate) const MAX_DOWNLOADS: usize = 8;

/// Keep bounded filesystem work off the async transport workers. Callers must
/// drain their workers on cancellation instead of abandoning blocking jobs.
pub(crate) async fn on_disk<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, CoreError> + Send + 'static,
) -> Result<T, CoreError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| CoreError::new(ErrorCode::StorageUnavailable))?
}

/// Metadata is only a capacity estimate; reuse always requires a full hash.
pub(crate) fn planned_size(
    directory: &PrivateDir,
    name: &str,
    executable: bool,
) -> Result<Option<u64>, CoreError> {
    #[cfg(target_os = "linux")]
    if executable {
        return super::executable::size(directory, name);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = executable;
    match directory.open_file(name) {
        Ok(file) => Ok(Some(native_file(&file)?.metadata().map_err(io)?.len())),
        Err(private_fs::Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(None)
        }
        Err(error) => Err(map_private_error(error)),
    }
}

pub(crate) fn io(error: std::io::Error) -> CoreError {
    crate::storage::map_io_error(error)
}

/// A download that broke while its body was being read: log the host and cause in
/// the session log, then report the same player-facing error as before.
pub(crate) fn interrupted(url: &str, error: &reqwest::Error) -> CoreError {
    crate::network_log::download_failed(url, error);
    CoreError::new(ErrorCode::NetworkUnavailable)
}

pub(crate) fn native_file(file: &private_fs::PrivateFile) -> Result<std::fs::File, CoreError> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsHandle;
        Ok(std::fs::File::from(
            file.as_handle().try_clone_to_owned().map_err(io)?,
        ))
    }
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        Ok(std::fs::File::from(
            file.as_fd().try_clone_to_owned().map_err(io)?,
        ))
    }
}

#[derive(Clone, Default)]
pub struct Cancellation {
    inner: Arc<(AtomicBool, Notify, std::sync::Mutex<()>)>,
}
impl Cancellation {
    pub fn cancel(&self) {
        let _commit = self
            .inner
            .2
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.inner.0.store(true, Ordering::SeqCst);
        self.inner.1.notify_waiters();
    }
    pub fn check(&self) -> Result<(), CoreError> {
        if self.inner.0.load(Ordering::SeqCst) {
            Err(CoreError::new(ErrorCode::OperationCancelled))
        } else {
            Ok(())
        }
    }
    /// Linearize cancellation against synchronous process creation. A cancel
    /// before commit prevents it; after commit the running process needs stop.
    pub(crate) fn commit<T>(
        &self,
        action: impl FnOnce() -> Result<T, CoreError>,
    ) -> Result<T, CoreError> {
        let _commit = self
            .inner
            .2
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.check()?;
        action()
    }
    pub async fn cancelled(&self) {
        loop {
            let notified = self.inner.1.notified();
            if self.check().is_err() {
                return;
            }
            notified.await;
        }
    }
}

pub(crate) fn ensure_parent(
    root: &Path,
    relative: &str,
) -> Result<(PrivateDir, String), CoreError> {
    ensure_parent_policy(root, relative, false)
}

pub(crate) fn ensure_private_parent(
    root: &Path,
    relative: &str,
) -> Result<(PrivateDir, String), CoreError> {
    ensure_parent_policy(root, relative, true)
}

fn ensure_parent_policy(
    root: &Path,
    relative: &str,
    private: bool,
) -> Result<(PrivateDir, String), CoreError> {
    safe_path(relative)?;
    let mut directory = if private {
        PrivateDir::ensure(root)
    } else {
        PrivateDir::ensure_data(root)
    }
    .map_err(map_private_error)?;
    let mut parts = relative.split('/').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            return Ok((directory, part.into()));
        }
        directory = directory.ensure_dir(part).map_err(map_private_error)?;
        #[cfg(windows)]
        if part == ".artifact-locks" {
            directory.set_hidden().map_err(map_private_error)?;
        }
    }
    Err(invalid())
}

/// Inspect an optional cache alias without creating its directory hierarchy.
pub(crate) fn existing_parent(
    root: &Path,
    relative: &str,
) -> Result<Option<(PrivateDir, String)>, CoreError> {
    safe_path(relative)?;
    let path = Path::new(relative);
    let leaf = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(invalid)?;
    match PrivateDir::open_data(root.join(path.parent().ok_or_else(invalid)?)) {
        Ok(directory) => Ok(Some((directory, leaf.into()))),
        Err(private_fs::Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(None)
        }
        Err(error) => Err(map_private_error(error)),
    }
}

/// Holds the interprocess lock until the operation finishes.
pub(crate) struct ArtifactLock {
    // Retain both handles: closing a duplicate on Windows can release file locks.
    file: std::fs::File,
    _source: private_fs::PrivateFile,
}

#[cfg(target_os = "linux")]
impl Drop for ArtifactLock {
    fn drop(&mut self) {
        // A concurrent fork can retain these descriptors until its child execs.
        // Release the flock now so the next operation can acquire it immediately.
        let _ = self.file.unlock();
    }
}

/// Nonblocking coordination for directory migration and local audits.
pub(crate) fn try_lock(root: &Path, relative: &str) -> Result<Option<ArtifactLock>, CoreError> {
    try_lock_inner(root, relative, false)
}
pub(crate) fn try_lock_for_erasure(root: &Path) -> Result<Option<ArtifactLock>, CoreError> {
    try_lock_inner(root, ".installation.lock", true)
}
fn check_instance_root(
    root: &Path,
    directory: &PrivateDir,
    relative: &str,
    erasing: bool,
) -> Result<(), CoreError> {
    if relative == ".installation.lock" {
        use cap_fs_ext::MetadataExt;
        let original = super::directory_capability(directory)?
            .dir_metadata()
            .map_err(io)?;
        let current = PrivateDir::open(root).map_err(map_private_error)?;
        let current = super::directory_capability(&current)?
            .dir_metadata()
            .map_err(io)?;
        if original.dev() != current.dev() || original.ino() != current.ino() {
            return Err(super::invalid());
        }
        if !erasing && crate::registry::erasure::blocks_root(root)? {
            return Err(CoreError::new(ErrorCode::OperationBusy));
        }
    }
    Ok(())
}
fn try_lock_inner(
    root: &Path,
    relative: &str,
    erasing: bool,
) -> Result<Option<ArtifactLock>, CoreError> {
    let (directory, name) = ensure_parent(root, relative)?;
    let source = match directory.open_file(&name) {
        Ok(file) => file,
        Err(private_fs::Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            match directory.create(&name) {
                Ok(file) => file,
                Err(private_fs::Error::Io(error))
                    if error.kind() == std::io::ErrorKind::AlreadyExists =>
                {
                    directory.open_file(&name).map_err(map_private_error)?
                }
                Err(error) => return Err(map_private_error(error)),
            }
        }
        Err(error) => return Err(map_private_error(error)),
    };
    #[cfg(windows)]
    source.set_hidden().map_err(map_private_error)?;
    let file = native_file(&source)?;
    match file.try_lock() {
        Ok(()) => {
            let guard = ArtifactLock {
                file,
                _source: source,
            };
            private_fs::verify_data(&guard.file).map_err(map_private_error)?;
            check_instance_root(root, &directory, relative, erasing)?;
            Ok(Some(guard))
        }
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => Err(io(error)),
    }
}

pub(crate) async fn lock(
    root: &Path,
    relative: &str,
    cancel: &Cancellation,
) -> Result<ArtifactLock, CoreError> {
    let (directory, name) = ensure_parent(root, relative)?;
    let file = match directory.open_file(&name) {
        Ok(file) => file,
        Err(private_fs::Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            match directory.create(&name) {
                Ok(file) => file,
                Err(private_fs::Error::Io(error))
                    if error.kind() == std::io::ErrorKind::AlreadyExists =>
                {
                    directory.open_file(&name).map_err(map_private_error)?
                }
                Err(error) => return Err(map_private_error(error)),
            }
        }
        Err(error) => return Err(map_private_error(error)),
    };
    let source = file;
    #[cfg(windows)]
    source.set_hidden().map_err(map_private_error)?;
    let file = native_file(&source)?;
    loop {
        cancel.check()?;
        match file.try_lock() {
            Ok(()) => {
                let guard = ArtifactLock {
                    file,
                    _source: source,
                };
                private_fs::verify_data(&guard.file).map_err(map_private_error)?;
                check_instance_root(root, &directory, relative, false)?;
                return Ok(guard);
            }
            Err(std::fs::TryLockError::WouldBlock) => tokio::select! {
                _ = cancel.cancelled() => cancel.check()?,
                _ = tokio::time::sleep(Duration::from_millis(50)) => {},
            },
            Err(std::fs::TryLockError::Error(error)) => return Err(io(error)),
        }
    }
}

pub(crate) fn verified_file(
    directory: &PrivateDir,
    name: &str,
    artifact: &Artifact,
) -> Result<bool, CoreError> {
    let file = match directory.open_file(name) {
        Ok(file) => file,
        Err(private_fs::Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(false);
        }
        Err(error) => return Err(map_private_error(error)),
    };
    verified_open_file(&file, artifact)
}

pub(super) fn verified_open_file(
    file: &private_fs::PrivateFile,
    artifact: &Artifact,
) -> Result<bool, CoreError> {
    // These are public game artifacts, not credential files. Retain the private
    // handle and verify its identity/permissions at both boundaries; hash through
    // a duplicate of that same handle instead of repeating ACL queries per chunk.
    let mut input = native_file(file)?;
    if input.metadata().map_err(io)?.len() != artifact.size {
        return Ok(false);
    }
    let mut buffer = [0; 64 * 1024];
    let mut hash = Sha1::new();
    loop {
        let count = input.read(&mut buffer).map_err(io)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    file.verify().map_err(map_private_error)?;
    Ok(format!("{:x}", hash.finalize()) == artifact.sha1)
}

pub(crate) fn verified_planned_file(
    directory: &PrivateDir,
    name: &str,
    artifact: &Artifact,
    executable: bool,
) -> Result<bool, CoreError> {
    #[cfg(target_os = "linux")]
    if executable {
        return super::executable::matches(directory, name, artifact);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = executable;
    verified_file(directory, name, artifact)
}

pub(crate) fn cleanup_partials(directory: &PrivateDir, path: &Path) -> Result<(), CoreError> {
    for entry in std::fs::read_dir(path).map_err(io)? {
        let entry = entry.map_err(io)?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(hex) = name
            .strip_prefix(".private-fs-")
            .and_then(|name| name.strip_suffix(".tmp"))
        else {
            continue;
        };
        if hex.len() != 32 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue;
        }
        directory.open_file(name).map_err(map_private_error)?;
        std::fs::remove_file(entry.path()).map_err(io)?;
    }
    Ok(())
}

fn legacy_alias(relative: &str, artifact: &Artifact) -> Result<Option<String>, CoreError> {
    if artifact.path.is_some() && relative == super::plan::library_cache_path(artifact)? {
        return Ok(Some(format!(
            "libraries/{}",
            artifact.path.as_ref().ok_or_else(invalid)?
        )));
    }
    if let Some(name) = relative.strip_prefix("assets/indexes/")
        && let Some(id) = name.strip_suffix(&format!("-{}.json", artifact.sha1))
        && !id.contains('/')
    {
        safe_path(id)?;
        return Ok(Some(format!("assets/indexes/{id}.json")));
    }
    Ok(None)
}

fn import_verified(
    paths: &AppPaths,
    alias: &str,
    directory: &PrivateDir,
    name: &str,
    artifact: &Artifact,
    cancel: &Cancellation,
) -> Result<bool, CoreError> {
    let Some((source, leaf)) = existing_parent(paths.root(), alias)? else {
        return Ok(false);
    };
    let mut input = match source.open_file(leaf) {
        Ok(file) => file,
        Err(private_fs::Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(false);
        }
        Err(error) => return Err(map_private_error(error)),
    };
    if native_file(&input)?.metadata().map_err(io)?.len() != artifact.size {
        return Ok(false);
    }
    let mut output = directory.atomic_durable(name).map_err(map_private_error)?;
    let mut hash = Sha1::new();
    let mut count = 0u64;
    let mut buffer = [0; 64 * 1024];
    loop {
        cancel.check()?;
        let size = input.read(&mut buffer).map_err(io)?;
        if size == 0 {
            break;
        }
        count += size as u64;
        if count > artifact.size {
            return Ok(false);
        }
        hash.update(&buffer[..size]);
        output.write_all(&buffer[..size]).map_err(io)?;
    }
    if count != artifact.size || format!("{:x}", hash.finalize()) != artifact.sha1 {
        return Ok(false);
    }
    cancel.check()?;
    output.commit().map_err(map_private_error)?;
    Ok(true)
}

#[derive(Clone, Copy, Debug)]
pub struct DownloadProgress {
    pub bytes: u64,
    pub total: u64,
    pub reused: bool,
}

#[derive(Clone)]
pub struct Downloader {
    client: reqwest::Client,
    #[cfg(test)]
    test_base: Option<String>,
}

struct CacheRequest<'a> {
    relative: &'a str,
    artifact: &'a Artifact,
    executable: bool,
}

struct CacheDirectory {
    directory: PrivateDir,
    // Retain the writer lease inside blocking jobs as well as async transport.
    _guard: ArtifactLock,
}

impl CacheRequest<'_> {
    fn validate(&self) -> Result<(), CoreError> {
        self.artifact.validate()?;
        safe_path(self.relative)?;
        if (self.executable && !self.relative.starts_with("runtime/"))
            || !["libraries/", "assets/", "versions/", "runtime/"]
                .iter()
                .any(|prefix| self.relative.starts_with(prefix))
        {
            return Err(invalid());
        }
        Ok(())
    }

    fn parent(&self) -> &str {
        self.relative
            .rsplit_once('/')
            .map_or("", |(parent, _)| parent)
    }
}

impl Downloader {
    pub fn new() -> Result<Self, CoreError> {
        let client = reqwest::Client::builder()
            .user_agent(concat!(
                "PanitaClient/",
                env!("CARGO_PKG_VERSION"),
                " (+https://www.panitacraft.com/)"
            ))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 4 || official_url(attempt.url().as_str()).is_err() {
                    attempt.stop()
                } else {
                    attempt.follow()
                }
            }))
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(600))
            .build()
            .map_err(|_| invalid())?;
        Ok(Self {
            client,
            #[cfg(test)]
            test_base: None,
        })
    }

    async fn response(
        &self,
        url: &str,
        cancel: &Cancellation,
    ) -> Result<reqwest::Response, CoreError> {
        official_url(url)?;
        #[cfg(test)]
        let url = self.test_base.as_deref().unwrap_or(url);
        for attempt in 0..3 {
            cancel.check()?;
            let result = tokio::select! {
                _ = cancel.cancelled() => return Err(CoreError::new(ErrorCode::OperationCancelled)),
                response = self.client.get(url).send() => response,
            };
            match result {
                Ok(response) if response.status().is_success() => return Ok(response),
                Ok(response)
                    if response.status().is_server_error()
                        || response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS =>
                {
                    crate::network_log::download_status(url, response.status().as_u16());
                }
                Ok(response) => {
                    crate::network_log::download_status(url, response.status().as_u16());
                    return Err(CoreError::new(ErrorCode::ServiceUnavailable));
                }
                Err(error) => crate::network_log::download_failed(url, &error),
            }
            if attempt < 2 {
                tokio::select! {
                    _ = cancel.cancelled() => return Err(CoreError::new(ErrorCode::OperationCancelled)),
                    _ = tokio::time::sleep(Duration::from_millis(250 << attempt)) => {},
                }
            }
        }
        Err(CoreError::new(ErrorCode::NetworkUnavailable))
    }

    /// The two bootstrap indexes publish no checksum. TLS/host allowlisting and a body
    /// limit authenticate acquisition; their exact bytes are fingerprinted in the install lock.
    pub async fn document(&self, url: &str, cancel: &Cancellation) -> Result<Vec<u8>, CoreError> {
        let mut response = self.response(url, cancel).await?;
        let mut bytes = Vec::new();
        loop {
            let chunk = tokio::select! {
                _ = cancel.cancelled() => return Err(CoreError::new(ErrorCode::OperationCancelled)),
                chunk = response.chunk() => chunk.map_err(|error| interrupted(url, &error))?,
            };
            let Some(chunk) = chunk else {
                break;
            };
            if bytes.len() + chunk.len() > 8 * 1024 * 1024 {
                return Err(invalid());
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    pub async fn cache(
        &self,
        paths: &AppPaths,
        relative: &str,
        artifact: &Artifact,
        cancel: &Cancellation,
        progress: &(dyn Fn(DownloadProgress) + Sync),
    ) -> Result<PathBuf, CoreError> {
        self.cache_request(
            paths,
            CacheRequest {
                relative,
                artifact,
                executable: false,
            },
            cancel,
            progress,
        )
        .await
    }

    pub(crate) async fn cache_planned(
        &self,
        paths: &AppPaths,
        file: &super::plan::PlannedArtifact,
        cancel: &Cancellation,
        progress: &(dyn Fn(DownloadProgress) + Sync),
    ) -> Result<PathBuf, CoreError> {
        self.cache_request(
            paths,
            CacheRequest {
                relative: &file.destination,
                artifact: &file.artifact,
                executable: file.executable,
            },
            cancel,
            progress,
        )
        .await
    }

    async fn cache_request(
        &self,
        paths: &AppPaths,
        request: CacheRequest<'_>,
        cancel: &Cancellation,
        progress: &(dyn Fn(DownloadProgress) + Sync),
    ) -> Result<PathBuf, CoreError> {
        request.validate()?;
        let directory = Self::cache_directory(paths, &request, cancel).await?;
        self.cache_in_directory(paths, request, directory, cancel, progress)
            .await
    }

    /// One batch owns one parent-directory lease. Other processes use the same
    /// lock, and no task acquires a second directory lease while holding it.
    pub(crate) async fn cache_batch(
        &self,
        paths: &AppPaths,
        files: &[super::plan::PlannedArtifact],
        cancel: &Cancellation,
        progress: &(dyn Fn(DownloadProgress) + Sync),
    ) -> Result<(), CoreError> {
        let first = files.first().ok_or_else(invalid)?;
        let first = CacheRequest {
            relative: &first.destination,
            artifact: &first.artifact,
            executable: first.executable,
        };
        for file in files {
            let request = CacheRequest {
                relative: &file.destination,
                artifact: &file.artifact,
                executable: file.executable,
            };
            request.validate()?;
            if request.parent() != first.parent() {
                return Err(invalid());
            }
        }
        let directory = Self::cache_directory(paths, &first, cancel).await?;
        for file in files {
            self.cache_in_directory(
                paths,
                CacheRequest {
                    relative: &file.destination,
                    artifact: &file.artifact,
                    executable: file.executable,
                },
                directory.clone(),
                cancel,
                progress,
            )
            .await?;
        }
        Ok(())
    }

    async fn cache_directory(
        paths: &AppPaths,
        request: &CacheRequest<'_>,
        cancel: &Cancellation,
    ) -> Result<Arc<CacheDirectory>, CoreError> {
        let key = format!(
            "{:x}",
            Sha1::digest(request.parent().to_ascii_lowercase().as_bytes())
        );
        let guard = lock(paths.root(), &format!(".artifact-locks/{key}.lock"), cancel).await?;
        let paths = paths.clone();
        let relative = request.relative.to_owned();
        let cancel = cancel.clone();
        on_disk(move || {
            cancel.check()?;
            let (directory, _) = ensure_parent(paths.root(), &relative)?;
            let parent = relative.rsplit_once('/').map_or("", |(parent, _)| parent);
            cleanup_partials(&directory, &paths.root().join(parent))?;
            Ok(Arc::new(CacheDirectory {
                directory,
                _guard: guard,
            }))
        })
        .await
    }

    async fn cache_in_directory(
        &self,
        paths: &AppPaths,
        request: CacheRequest<'_>,
        context: Arc<CacheDirectory>,
        cancel: &Cancellation,
        progress: &(dyn Fn(DownloadProgress) + Sync),
    ) -> Result<PathBuf, CoreError> {
        let CacheRequest {
            relative,
            artifact,
            executable,
        } = request;
        let name = relative.rsplit('/').next().ok_or_else(invalid)?.to_owned();
        let reused = {
            let context = context.clone();
            let paths = paths.clone();
            let relative = relative.to_owned();
            let name = name.clone();
            let artifact = artifact.clone();
            let cancel = cancel.clone();
            on_disk(move || {
                cancel.check()?;
                let directory = &context.directory;
                let reused = if verified_planned_file(directory, &name, &artifact, executable)? {
                    #[cfg(target_os = "linux")]
                    if executable {
                        super::executable::enable(directory, &name)?;
                    }
                    true
                } else if let Some(alias) = legacy_alias(&relative, &artifact)? {
                    import_verified(&paths, &alias, directory, &name, &artifact, &cancel)?
                } else {
                    false
                };
                cancel.check()?;
                Ok(reused)
            })
            .await?
        };
        if reused {
            progress(DownloadProgress {
                bytes: artifact.size,
                total: artifact.size,
                reused: true,
            });
            return Ok(paths.root().join(relative));
        }
        let mut response = self.response(&artifact.url, cancel).await?;
        if response
            .content_length()
            .is_some_and(|length| length != artifact.size)
        {
            return Err(CoreError::new(ErrorCode::ArtifactMismatch));
        }
        let staged = executable && cfg!(target_os = "linux");
        let target = if staged {
            format!(".private-fs-{}.tmp", uuid::Uuid::new_v4().simple())
        } else {
            name.clone()
        };
        let mut output = {
            let context = context.clone();
            let target = target.clone();
            let cancel = cancel.clone();
            on_disk(move || {
                cancel.check()?;
                context
                    .directory
                    .atomic_durable(&target)
                    .map_err(map_private_error)
            })
            .await?
        };
        let mut hash = Sha1::new();
        let mut count = 0u64;
        loop {
            let chunk = tokio::select! {
                _ = cancel.cancelled() => return Err(CoreError::new(ErrorCode::OperationCancelled)),
                chunk = response.chunk() => chunk.map_err(|error| interrupted(&artifact.url, &error))?,
            };
            let Some(chunk) = chunk else {
                break;
            };
            count += chunk.len() as u64;
            if count > artifact.size {
                return Err(CoreError::new(ErrorCode::ArtifactMismatch));
            }
            hash.update(&chunk);
            output.write_all(&chunk).map_err(io)?;
            progress(DownloadProgress {
                bytes: count,
                total: artifact.size,
                reused: false,
            });
        }
        if count != artifact.size || format!("{:x}", hash.finalize()) != artifact.sha1 {
            return Err(CoreError::new(ErrorCode::ArtifactMismatch));
        }
        cancel.check()?;
        let cancellation = cancel.clone();
        on_disk(move || {
            let _context = context;
            cancellation.check()?;
            output.commit().map_err(map_private_error)?;
            #[cfg(target_os = "linux")]
            if staged {
                super::executable::publish(&_context.directory, &target, &name)?;
            }
            Ok(())
        })
        .await?;
        Ok(paths.root().join(relative))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    struct Server {
        base: String,
        requests: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }
    impl Server {
        fn new(body: Vec<u8>, advertised: usize, delay: Duration) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap_or_else(|_| panic!("listener"));
            let base = format!(
                "http://{}/artifact",
                listener.local_addr().unwrap_or_else(|_| panic!("address"))
            );
            listener
                .set_nonblocking(true)
                .unwrap_or_else(|_| panic!("nonblocking"));
            let stop = Arc::new(AtomicBool::new(false));
            let requests = Arc::new(AtomicUsize::new(0));
            let flag = stop.clone();
            let count = requests.clone();
            let handle = std::thread::spawn(move || {
                while !flag.load(Ordering::SeqCst) {
                    if let Ok((mut socket, _)) = listener.accept() {
                        // Windows accept inherits the listener's nonblocking mode.
                        assert!(socket.set_nonblocking(false).is_ok());
                        let _ = socket.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut request = Vec::new();
                        while !request.ends_with(b"\r\n\r\n") && request.len() < 16 * 1024 {
                            let mut buffer = [0; 1024];
                            match socket.read(&mut buffer) {
                                Ok(0) | Err(_) => break,
                                Ok(count) => request.extend_from_slice(&buffer[..count]),
                            }
                        }
                        if !request.starts_with(b"GET ") || !request.ends_with(b"\r\n\r\n") {
                            continue;
                        }
                        count.fetch_add(1, Ordering::SeqCst);
                        let _ = write!(
                            socket,
                            "HTTP/1.1 200 OK\r\nContent-Length: {advertised}\r\nConnection: close\r\n\r\n"
                        );
                        let _ = socket.flush();
                        std::thread::sleep(delay);
                        let _ = socket.write_all(&body);
                    } else {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            });
            Self {
                base,
                requests,
                stop,
                handle: Some(handle),
            }
        }
        fn downloader(&self) -> Downloader {
            Downloader {
                client: reqwest::Client::builder()
                    .no_proxy()
                    .build()
                    .unwrap_or_else(|_| panic!("client")),
                test_base: Some(self.base.clone()),
            }
        }
    }
    impl Drop for Server {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }
    fn artifact(bytes: &[u8]) -> Artifact {
        Artifact {
            url: "https://libraries.minecraft.net/test.jar".into(),
            sha1: format!("{:x}", Sha1::digest(bytes)),
            size: bytes.len() as u64,
            path: None,
        }
    }
    fn paths() -> AppPaths {
        AppPaths::new(
            std::env::temp_dir().join(format!("panita-download-{}", uuid::Uuid::new_v4())),
        )
        .unwrap_or_else(|_| panic!("paths"))
    }

    #[tokio::test]
    async fn batches_reuse_verified_files_repair_same_size_corruption_and_scan_once() {
        let bytes = b"verified";
        let server = Server::new(bytes.to_vec(), bytes.len(), Duration::ZERO);
        let downloader = server.downloader();
        let paths = paths();
        let files: Vec<_> = (0..12)
            .map(|index| super::super::plan::PlannedArtifact {
                destination: format!("libraries/batch/{index}.jar"),
                artifact: artifact(bytes),
                executable: false,
            })
            .collect();
        let cancel = Cancellation::default();
        // Competing operations must use one shared lease and download each file once.
        let (first, second) = tokio::join!(
            downloader.cache_batch(&paths, &files, &cancel, &|_| {}),
            downloader.cache_batch(&paths, &files, &cancel, &|_| {})
        );
        assert!(first.is_ok() && second.is_ok(), "{first:?}, {second:?}");
        assert_eq!(server.requests.load(Ordering::SeqCst), 12);
        let (directory, name) = ensure_parent(paths.root(), &files[0].destination)
            .unwrap_or_else(|_| panic!("directory"));
        directory
            .write_atomic_durable(&name, b"tampered")
            .unwrap_or_else(|_| panic!("same-size corruption"));
        let stale = format!(".private-fs-{}.tmp", uuid::Uuid::new_v4().simple());
        let scanned = AtomicBool::new(false);
        let reused = AtomicUsize::new(0);
        downloader
            .cache_batch(&paths, &files, &cancel, &|progress| {
                if progress.bytes == progress.total && progress.reused {
                    reused.fetch_add(1, Ordering::SeqCst);
                }
                if !scanned.swap(true, Ordering::SeqCst) {
                    // A later batch must scan again, but this batch must not rescan
                    // the directory for each subsequent artifact.
                    directory
                        .write_atomic_durable(&stale, b"abandoned")
                        .unwrap_or_else(|_| panic!("partial"));
                }
            })
            .await
            .unwrap_or_else(|error| panic!("batch: {error:?}"));
        assert_eq!(server.requests.load(Ordering::SeqCst), 13);
        assert_eq!(reused.load(Ordering::SeqCst), 11);
        assert!(paths.root().join("libraries/batch").join(&stale).exists());
        assert!(verified_file(&directory, &name, &files[0].artifact).unwrap_or(false));
        downloader
            .cache_batch(&paths, &files, &cancel, &|_| {})
            .await
            .unwrap_or_else(|_| panic!("reuse"));
        assert!(!paths.root().join("libraries/batch").join(stale).exists());
        assert_eq!(server.requests.load(Ordering::SeqCst), 13);
    }

    #[tokio::test]
    async fn cancelled_batches_release_the_lease_and_reject_mixed_or_unsafe_parents() {
        let bytes = b"verified";
        let server = Server::new(bytes.to_vec(), bytes.len(), Duration::ZERO);
        let downloader = server.downloader();
        let paths = paths();
        let mut files: Vec<_> = ["libraries/batch/a.jar", "libraries/batch/b.jar"]
            .into_iter()
            .map(|destination| super::super::plan::PlannedArtifact {
                destination: destination.into(),
                artifact: artifact(bytes),
                executable: false,
            })
            .collect();
        let cancel = Cancellation::default();
        let result = downloader
            .cache_batch(&paths, &files, &cancel, &|progress| {
                if progress.bytes == progress.total {
                    cancel.cancel();
                }
            })
            .await;
        assert_eq!(
            result.err().map(|error| error.code()),
            Some(ErrorCode::OperationCancelled)
        );
        assert_eq!(server.requests.load(Ordering::SeqCst), 1);
        assert!(!paths.root().join(&files[1].destination).exists());
        downloader
            .cache_batch(&paths, &files, &Cancellation::default(), &|_| {})
            .await
            .unwrap_or_else(|_| panic!("resume after cancellation"));
        // Cancellation happened before atomic publication, so retry downloads
        // the first file again as well as the previously unstarted second file.
        assert_eq!(server.requests.load(Ordering::SeqCst), 3);
        for invalid in ["assets/other.jar", "libraries/../outside.jar"] {
            files[1].destination = invalid.into();
            assert!(
                downloader
                    .cache_batch(&paths, &files, &Cancellation::default(), &|_| {})
                    .await
                    .is_err()
            );
        }
        assert_eq!(server.requests.load(Ordering::SeqCst), 3);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn executable_runtime_download_reuse_and_repair_preserve_umask_and_execute_access() {
        use std::os::unix::fs::PermissionsExt;
        let bytes = b"verified runtime executable";
        let server = Server::new(bytes.to_vec(), bytes.len(), Duration::ZERO);
        let downloader = server.downloader();
        let paths = paths();
        let file = super::super::plan::PlannedArtifact {
            destination: "runtime/java-21-linux/bin/java".into(),
            artifact: artifact(bytes),
            executable: true,
        };
        let cancel = Cancellation::default();
        let local = paths.root().join(&file.destination);
        PrivateDir::ensure_data(paths.root()).unwrap_or_else(|_| panic!("data root"));
        let probe = paths.root().join("mode-probe");
        std::fs::write(&probe, b"ordinary permissions").unwrap_or_else(|_| panic!("mode probe"));
        let expected_mode = (std::fs::metadata(&probe)
            .unwrap_or_else(|_| panic!("probe metadata"))
            .permissions()
            .mode()
            & 0o7777)
            | 0o100;
        for _ in 0..2 {
            downloader
                .cache_planned(&paths, &file, &cancel, &|_| {})
                .await
                .unwrap_or_else(|error| panic!("executable cache: {error:?}"));
            assert_eq!(
                std::fs::metadata(&local)
                    .unwrap_or_else(|_| panic!("metadata"))
                    .permissions()
                    .mode()
                    & 0o7777,
                expected_mode
            );
            let (directory, leaf) =
                ensure_parent(paths.root(), &file.destination).unwrap_or_else(|_| panic!("parent"));
            assert!(
                verified_planned_file(&directory, &leaf, &file.artifact, true).unwrap_or(false)
            );
            assert!(
                PrivateDir::open(local.parent().unwrap_or_else(|| panic!("runtime parent")))
                    .unwrap_or_else(|_| panic!("private metadata view"))
                    .open_file(&leaf)
                    .is_err(),
                "metadata policy must remain 0600"
            );
        }
        assert_eq!(server.requests.load(Ordering::SeqCst), 1);
        std::fs::write(&local, vec![b'x'; bytes.len()])
            .unwrap_or_else(|_| panic!("corrupt fixture"));
        downloader
            .cache_planned(&paths, &file, &cancel, &|_| {})
            .await
            .unwrap_or_else(|error| panic!("repair executable: {error:?}"));
        assert_eq!(std::fs::read(&local).unwrap_or_default(), bytes);
        assert_eq!(server.requests.load(Ordering::SeqCst), 2);
        // Failed download verification must preserve the existing file and mode.
        let bad_server = Server::new(vec![b'y'; bytes.len()], bytes.len(), Duration::ZERO);
        std::fs::write(&local, vec![b'x'; bytes.len()])
            .unwrap_or_else(|_| panic!("corrupt fixture"));
        assert!(
            bad_server
                .downloader()
                .cache_planned(&paths, &file, &cancel, &|_| {})
                .await
                .is_err()
        );
        assert_eq!(
            std::fs::read(&local).unwrap_or_default(),
            vec![b'x'; bytes.len()]
        );
        assert_eq!(
            std::fs::metadata(&local)
                .unwrap_or_else(|_| panic!("metadata"))
                .permissions()
                .mode()
                & 0o7777,
            expected_mode
        );
        std::fs::remove_dir_all(paths.root()).unwrap_or_else(|_| panic!("cleanup"));
    }

    #[tokio::test]
    async fn verified_reuse_and_corruption_replacement() {
        let bytes = b"verified content";
        let server = Server::new(bytes.to_vec(), bytes.len(), Duration::ZERO);
        let downloader = server.downloader();
        let paths = paths();
        let cancel = Cancellation::default();
        let artifact = artifact(bytes);
        let relative = "libraries/test/file.jar";
        let file = downloader
            .cache(&paths, relative, &artifact, &cancel, &|_| {})
            .await
            .unwrap_or_else(|error| panic!("download: {error}"));
        downloader
            .cache(&paths, relative, &artifact, &cancel, &|progress| {
                assert!(progress.reused)
            })
            .await
            .unwrap_or_else(|_| panic!("reuse"));
        assert_eq!(server.requests.load(Ordering::SeqCst), 1);
        let (directory, name) =
            ensure_parent(paths.root(), relative).unwrap_or_else(|_| panic!("parent"));
        directory
            .write_atomic_durable(name, b"corrupt")
            .unwrap_or_else(|_| panic!("corrupt"));
        downloader
            .cache(&paths, relative, &artifact, &cancel, &|_| {})
            .await
            .unwrap_or_else(|_| panic!("repair cache"));
        assert_eq!(std::fs::read(file).ok().as_deref(), Some(bytes.as_slice()));
        assert_eq!(server.requests.load(Ordering::SeqCst), 2);
    }
    #[tokio::test]
    async fn changed_coordinate_hash_keeps_both_blobs_and_imports_legacy_cache() {
        let paths = paths();
        let old_bytes = b"old library";
        let new_bytes = b"new library";
        let old_server = Server::new(old_bytes.to_vec(), old_bytes.len(), Duration::ZERO);
        let new_server = Server::new(new_bytes.to_vec(), new_bytes.len(), Duration::ZERO);
        let mut old = artifact(old_bytes);
        old.path = Some("group/library/1/library.jar".into());
        let mut new = artifact(new_bytes);
        new.path = old.path.clone();
        let legacy = "libraries/group/library/1/library.jar";
        let cancel = Cancellation::default();
        old_server
            .downloader()
            .cache(&paths, legacy, &old, &cancel, &|_| {})
            .await
            .unwrap_or_else(|_| panic!("legacy"));
        let old_path =
            super::super::plan::library_cache_path(&old).unwrap_or_else(|_| panic!("old path"));
        let new_path =
            super::super::plan::library_cache_path(&new).unwrap_or_else(|_| panic!("new path"));
        assert_ne!(old_path, new_path);
        old_server
            .downloader()
            .cache(&paths, &old_path, &old, &cancel, &|progress| {
                assert!(progress.reused)
            })
            .await
            .unwrap_or_else(|_| panic!("import"));
        assert_eq!(old_server.requests.load(Ordering::SeqCst), 1);
        new_server
            .downloader()
            .cache(&paths, &new_path, &new, &cancel, &|_| {})
            .await
            .unwrap_or_else(|_| panic!("new blob"));
        assert_eq!(
            std::fs::read(paths.root().join(old_path)).ok().as_deref(),
            Some(old_bytes.as_slice())
        );
        assert_eq!(
            std::fs::read(paths.root().join(legacy)).ok().as_deref(),
            Some(old_bytes.as_slice())
        );
        assert_eq!(
            std::fs::read(paths.root().join(new_path)).ok().as_deref(),
            Some(new_bytes.as_slice())
        );
    }

    #[test]
    fn missing_legacy_cache_lookup_does_not_create_coordinate_directories() {
        let paths = paths();
        let (directory, _) = ensure_parent(paths.root(), "libraries/ab/blob.jar")
            .unwrap_or_else(|_| panic!("cache"));
        assert!(
            !import_verified(
                &paths,
                "libraries/group/library/1/library.jar",
                &directory,
                "blob.jar",
                &artifact(b"jar"),
                &Cancellation::default()
            )
            .unwrap_or_else(|_| panic!("lookup"))
        );
        assert!(!paths.root().join("libraries/group").exists());
        assert!(existing_parent(paths.root(), "../escape.jar").is_err());
        drop(directory);
        std::fs::remove_dir_all(paths.root()).unwrap_or_else(|_| panic!("cleanup"));
    }
    #[tokio::test]
    async fn hash_mismatch_truncation_and_cancel_leave_old_file_intact() {
        for (body, advertised, delay, cancelled) in [
            (b"wrong".to_vec(), 5, Duration::ZERO, false),
            (b"short".to_vec(), 10, Duration::ZERO, false),
            (b"valid data".to_vec(), 10, Duration::from_millis(200), true),
        ] {
            let server = Server::new(body, advertised, delay);
            let paths = paths();
            let relative = "assets/test";
            let (directory, name) =
                ensure_parent(paths.root(), relative).unwrap_or_else(|_| panic!("parent"));
            directory
                .write_atomic_durable(&name, b"old")
                .unwrap_or_else(|_| panic!("old"));
            let cancel = Cancellation::default();
            let bytes = if advertised == 5 {
                b"right".as_slice()
            } else {
                b"valid data".as_slice()
            };
            let downloader = server.downloader();
            let result = if cancelled {
                let expected = artifact(bytes);
                let request = downloader.cache(&paths, relative, &expected, &cancel, &|_| {});
                let trigger = async {
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    cancel.cancel();
                };
                tokio::join!(request, trigger).0
            } else {
                downloader
                    .cache(&paths, relative, &artifact(bytes), &cancel, &|_| {})
                    .await
            };
            assert!(result.is_err());
            assert_eq!(
                std::fs::read(paths.root().join(relative)).ok().as_deref(),
                Some(b"old".as_slice())
            );
            assert!(
                std::fs::read_dir(paths.root().join("assets"))
                    .unwrap_or_else(|_| panic!("dir"))
                    .all(|entry| entry.is_ok_and(|entry| !entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".private-fs-")))
            );
        }
    }
    #[tokio::test]
    #[cfg(windows)]
    async fn artifact_lock_files_and_directory_are_hidden_and_reusable() {
        use std::os::windows::fs::MetadataExt;
        let paths = paths();
        let relative = ".artifact-locks/visibility.lock";
        for _ in 0..2 {
            let guard = lock(paths.root(), relative, &Cancellation::default())
                .await
                .unwrap_or_else(|_| panic!("lock"));
            for path in [
                paths.root().join(".artifact-locks"),
                paths.root().join(relative),
            ] {
                assert_ne!(
                    std::fs::metadata(path)
                        .unwrap_or_else(|_| panic!("metadata"))
                        .file_attributes()
                        & 2,
                    0
                );
            }
            assert!(private_fs::verify_data(&guard.file).is_ok());
        }
        assert!(try_lock(paths.root(), relative).ok().flatten().is_some());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn artifact_lock_releases_while_an_inherited_descriptor_is_open() {
        let paths = paths();
        let relative = "locks/inherited.lock";
        let guard = try_lock(paths.root(), relative)
            .unwrap_or_else(|error| panic!("initial lock: {error}"))
            .unwrap_or_else(|| panic!("lock already held"));
        // A duplicate refers to the same open file description as a forked child.
        let inherited = guard
            .file
            .try_clone()
            .unwrap_or_else(|error| panic!("duplicate descriptor: {error}"));
        assert!(matches!(try_lock(paths.root(), relative), Ok(None)));
        drop(guard);
        let next = try_lock(paths.root(), relative)
            .unwrap_or_else(|error| panic!("reacquire lock: {error}"))
            .unwrap_or_else(|| panic!("duplicate descriptor kept the lock held"));
        drop(inherited);
        drop(next);
        assert!(std::fs::remove_dir_all(paths.root()).is_ok());
    }

    #[tokio::test]
    async fn racing_cache_writers_download_once_and_lock_wait_is_cancellable() {
        let bytes = b"verified";
        let server = Server::new(bytes.to_vec(), bytes.len(), Duration::from_millis(100));
        let downloader = server.downloader();
        let paths = paths();
        let cancel = Cancellation::default();
        let artifact = artifact(bytes);
        let (first, second) = tokio::join!(
            downloader.cache(&paths, "libraries/a.jar", &artifact, &cancel, &|_| {}),
            downloader.cache(&paths, "libraries/a.jar", &artifact, &cancel, &|_| {})
        );
        assert!(
            first.is_ok() && second.is_ok(),
            "cache writers: {first:?}, {second:?}"
        );
        assert_eq!(server.requests.load(Ordering::SeqCst), 1);
        let _guard = lock(paths.root(), "locks/test", &cancel)
            .await
            .unwrap_or_else(|_| panic!("lock"));
        let waiting = lock(paths.root(), "locks/test", &cancel);
        let trigger = async {
            tokio::time::sleep(Duration::from_millis(25)).await;
            cancel.cancel();
        };
        assert!(tokio::join!(waiting, trigger).0.is_err());
    }

    #[tokio::test]
    async fn lock_child() {
        let Some(root) = std::env::var_os("PANITA_TEST_ARTIFACT_LOCK_ROOT") else {
            return;
        };
        let root = PathBuf::from(root);
        let _guard = lock(&root, "locks/process.lock", &Cancellation::default())
            .await
            .unwrap_or_else(|_| panic!("child lock"));
        let directory = PrivateDir::open(&root).unwrap_or_else(|_| panic!("root"));
        directory
            .write_atomic_durable("child-acquired", b"yes")
            .unwrap_or_else(|_| panic!("marker"));
    }

    #[tokio::test]
    async fn process_lock_excludes_an_independent_writer() {
        let paths = paths();
        let guard = lock(paths.root(), "locks/process.lock", &Cancellation::default())
            .await
            .unwrap_or_else(|_| panic!("parent lock"));
        let executable = std::env::current_exe().unwrap_or_else(|_| panic!("executable"));
        let mut child = std::process::Command::new(executable)
            .args([
                "--exact",
                "minecraft::download::tests::lock_child",
                "--nocapture",
            ])
            .env("PANITA_TEST_ARTIFACT_LOCK_ROOT", paths.root())
            .spawn()
            .unwrap_or_else(|_| panic!("child"));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!paths.root().join("child-acquired").exists());
        drop(guard);
        let started = std::time::Instant::now();
        loop {
            if let Some(status) = child.try_wait().unwrap_or_else(|_| panic!("wait")) {
                assert!(status.success());
                break;
            }
            if started.elapsed() > Duration::from_secs(10) {
                let _ = child.kill();
                panic!("child lock timeout");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(paths.root().join("child-acquired").is_file());
    }

    #[test]
    fn existing_directory_redirect_is_rejected_before_writing() {
        let paths = paths();
        let outside = paths.root().with_extension("outside");
        PrivateDir::ensure(&outside).unwrap_or_else(|_| panic!("outside fixture"));
        ensure_parent(paths.root(), "libraries/placeholder")
            .unwrap_or_else(|_| panic!("libraries"));
        let link = paths.root().join("libraries").join("redirect");
        #[cfg(windows)]
        {
            let result = std::process::Command::new("cmd")
                .args(["/D", "/C", "mklink", "/J"])
                .arg(&link)
                .arg(&outside)
                .output()
                .unwrap_or_else(|_| panic!("junction command"));
            assert!(
                result.status.success(),
                "junction creation failed: {} {}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap_or_else(|_| panic!("symlink"));
        assert!(ensure_parent(paths.root(), "libraries/redirect/payload.jar").is_err());
        assert!(!outside.join("payload.jar").exists());
    }
}
