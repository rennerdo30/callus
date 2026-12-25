//! One local embedding model and consolidation loop per user, database and model cache.
//! The OS releases the election lock on process death. Only scrubbed text crosses
//! the local transport, never the MCP session, repository context or database.
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use callus_core::{EmbedError, Embedder, resolve_local_model_dir};
use callus_store::KnowledgeStore;
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    time::{sleep, timeout},
};

const MAX_FRAME: usize = 1024 * 1024;
const WAIT: Duration = Duration::from_secs(3);

fn identifier(digest: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut name = String::with_capacity(32);
    for byte in digest.iter().take(16) {
        let _ = write!(name, "{byte:02x}");
    }
    name
}

#[derive(Debug)]
struct Client {
    base: PathBuf,
    dims: usize,
}

pub(crate) fn start(
    db: &Path,
    store: Arc<dyn KnowledgeStore>,
    model: Arc<dyn Embedder>,
) -> io::Result<Arc<dyn Embedder>> {
    let mut dir = std::env::home_dir().ok_or_else(|| io::Error::other("missing home directory"))?;
    dir.push(".callus");
    dir.push("ipc");
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if dir.metadata()?.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::other("private Callus IPC directory required"));
        }
    }
    let mut hash = Sha256::new();
    hash.update(db.canonicalize()?.as_os_str().as_encoded_bytes());
    hash.update([0]);
    hash.update(
        std::path::absolute(resolve_local_model_dir())?
            .as_os_str()
            .as_encoded_bytes(),
    );
    let base = dir.join(identifier(&hash.finalize()));
    let (client, _host) = participate(base, store, model)?;
    Ok(client)
}

fn participate(
    base: PathBuf,
    store: Arc<dyn KnowledgeStore>,
    model: Arc<dyn Embedder>,
) -> io::Result<(Arc<Client>, tokio::task::JoinHandle<()>)> {
    let client = Arc::new(Client {
        base: base.clone(),
        dims: model.dims(),
    });
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(base.with_extension("lock"))?;
    let host = tokio::spawn(async move {
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(fs::TryLockError::WouldBlock) => sleep(Duration::from_millis(500)).await,
                Err(fs::TryLockError::Error(_)) => return,
            }
        }
        let worker = async {
            loop {
                crate::worker::consolidate_once(
                    &store,
                    &model,
                    90,
                    &crate::adapters::now_iso_utc(),
                )
                .await;
                sleep(Duration::from_secs(60)).await;
            }
        };
        // A failed listener or stalled model must yield to a healthy follower.
        tokio::select! {
            _ = listen(&base, &model) => {},
            () = worker => {},
        }
        let _ = fs::write(base.with_extension("key"), []);

        drop(lock);
    });
    Ok((client, host))
}

async fn read_frame(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<Vec<u8>> {
    let len = stream.read_u32().await? as usize;
    if len > MAX_FRAME {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes).await?;
    Ok(bytes)
}

async fn write_frame(stream: &mut (impl AsyncWrite + Unpin), data: &[u8]) -> io::Result<()> {
    if data.len() > MAX_FRAME {
        return Err(io::ErrorKind::InvalidData.into());
    }
    stream
        .write_u32(u32::try_from(data.len()).map_err(io::Error::other)?)
        .await?;
    stream.write_all(data).await
}

async fn handle(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    model: &Arc<dyn Embedder>,
    key: &[u8; 32],
) -> io::Result<bool> {
    let texts: Vec<String> = timeout(WAIT, async {
        let mut proof = [0; 16];
        stream.read_exact(&mut proof).await?;
        if proof != key[..16] {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        stream.write_all(&key[16..]).await?;
        Ok::<_, io::Error>(serde_json::from_slice(&read_frame(&mut stream).await?)?)
    })
    .await??;
    if texts.len() > 32 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let Ok(result) = timeout(
        Duration::from_secs(if cfg!(test) { 1 } else { 25 }),
        model.embed_batch_strict(&texts),
    )
    .await
    else {
        return Ok(false);
    };
    let result = result.ok();
    timeout(
        WAIT,
        write_frame(&mut stream, &serde_json::to_vec(&result)?),
    )
    .await??;
    // Keep the Windows server pipe open until the client drains the response.
    timeout(WAIT, stream.read_u8()).await??;
    Ok(true)
}

#[cfg(windows)]
fn pipe(key: &[u8; 32]) -> String {
    format!(r"\\.\pipe\callus-{}", identifier(&Sha256::digest(key)))
}

async fn listen(base: &Path, model: &Arc<dyn Embedder>) -> io::Result<()> {
    let mut key = [0u8; 32];
    getrandom::fill(&mut key).map_err(|_| io::Error::other("IPC initialization failed"))?;
    #[cfg(windows)]
    let mut listener = tokio::net::windows::named_pipe::ServerOptions::new()
        .first_pipe_instance(true)
        .create(pipe(&key))?;
    #[cfg(unix)]
    let listener = {
        let path = base.with_extension("sock");
        if path.exists() {
            fs::remove_file(&path)?;
        }
        tokio::net::UnixListener::bind(path)?
    };
    fs::write(base.with_extension("key"), key)?;
    loop {
        #[cfg(windows)]
        let stream = {
            listener.connect().await?;
            let next = tokio::net::windows::named_pipe::ServerOptions::new().create(pipe(&key))?;
            std::mem::replace(&mut listener, next)
        };
        #[cfg(unix)]
        let stream = listener.accept().await?.0;
        if matches!(handle(stream, model, &key).await, Ok(false)) {
            return Err(io::ErrorKind::TimedOut.into());
        }
    }
}

async fn connect(base: &Path) -> io::Result<impl AsyncRead + AsyncWrite + Unpin + Send> {
    let key: [u8; 32] = fs::read(base.with_extension("key"))?
        .try_into()
        .map_err(|_| io::ErrorKind::InvalidData)?;
    #[cfg(windows)]
    let mut stream = tokio::net::windows::named_pipe::ClientOptions::new().open(pipe(&key))?;
    #[cfg(unix)]
    let mut stream = tokio::net::UnixStream::connect(base.with_extension("sock")).await?;
    stream.write_all(&key[..16]).await?;
    let mut proof = [0; 16];
    stream.read_exact(&mut proof).await?;
    if proof != key[16..] {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(stream)
}

impl Client {
    async fn request(&self, texts: &[String]) -> io::Result<Vec<Vec<f32>>> {
        let mut stream = timeout(Duration::from_millis(1500), async {
            loop {
                if let Ok(stream) = connect(&self.base).await {
                    break Ok::<_, io::Error>(stream);
                }
                if self
                    .base
                    .with_extension("key")
                    .metadata()
                    .is_ok_and(|m| m.len() == 0)
                {
                    return Err(io::Error::other("local listener unavailable"));
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await??;
        write_frame(&mut stream, &serde_json::to_vec(texts)?).await?;
        let result: Option<Vec<Vec<f32>>> =
            serde_json::from_slice(&read_frame(&mut stream).await?)?;
        stream.write_u8(1).await?;
        result
            .filter(|v| v.len() == texts.len() && v.iter().all(|row| row.len() == self.dims))
            .ok_or_else(|| io::Error::other("local inference unavailable"))
    }
}

#[async_trait]
impl Embedder for Client {
    fn dims(&self) -> usize {
        self.dims
    }
    fn is_enabled(&self) -> bool {
        true
    }
    fn provider_name(&self) -> &'static str {
        "local"
    }
    async fn embed(&self, text: &str) -> Result<Option<Vec<f32>>, EmbedError> {
        Ok(self
            .embed_batch_strict(&[text.to_owned()])
            .await
            .ok()
            .and_then(|mut v| v.pop()))
    }
    async fn embed_batch_strict(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, EmbedError> {
        timeout(Duration::from_secs(30), self.request(texts))
            .await
            .map_err(|_| EmbedError::Timeout(Duration::from_secs(30)))?
            .map_err(|e| EmbedError::Local(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use callus_store::SqliteStore;

    #[derive(Debug)]
    struct Marker(f32);

    #[async_trait]
    impl Embedder for Marker {
        fn dims(&self) -> usize {
            384
        }
        fn is_enabled(&self) -> bool {
            true
        }
        async fn embed(&self, _: &str) -> Result<Option<Vec<f32>>, EmbedError> {
            Ok(Some(vec![self.0; 384]))
        }
        async fn embed_batch_strict(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, EmbedError> {
            if texts.first().is_some_and(|t| t == "stall") {
                std::future::pending::<()>().await;
            }
            Ok(vec![vec![self.0; 384]; texts.len()])
        }
    }

    #[tokio::test]
    async fn clients_share_one_model_and_take_over_after_exit()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let base = dir.path().join("model");
        let store: Arc<dyn KnowledgeStore> =
            Arc::new(SqliteStore::open(dir.path().join("test.db"), 384)?);
        let (a, leader) = participate(base.clone(), Arc::clone(&store), Arc::new(Marker(1.0)))?;
        assert_eq!(a.embed("warmup").await?, Some(vec![1.0; 384]));
        let (b, follower) = participate(base, store, Arc::new(Marker(2.0)))?;
        let (one, two) = tokio::join!(a.embed("one"), b.embed("two"));
        assert_eq!(one?, Some(vec![1.0; 384]));
        assert_eq!(two?, Some(vec![1.0; 384]));
        assert!(b.embed("stall").await?.is_none());
        timeout(Duration::from_secs(3), leader).await??;
        sleep(Duration::from_millis(650)).await;
        assert_eq!(b.embed("takeover").await?, Some(vec![2.0; 384]));
        follower.abort();
        let _ = follower.await;
        Ok(())
    }

    #[tokio::test]
    async fn failed_listener_degrades_immediately() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let base = dir.path().join("missing");
        fs::write(base.with_extension("key"), [])?;
        let client = Client { base, dims: 384 };
        assert!(
            timeout(Duration::from_millis(250), client.request(&[]))
                .await?
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn rejects_oversized_frame_before_allocating_body() {
        let bytes = u32::MAX.to_be_bytes();
        assert!(
            matches!(read_frame(&mut &bytes[..]).await, Err(e) if e.kind()==io::ErrorKind::InvalidData)
        );
    }
}
