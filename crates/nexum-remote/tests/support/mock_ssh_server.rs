//! インプロセス決定論的 SSH/SFTP/Direct-TCPIP モックサーバー。
//!
//! - `russh::server` + `russh_sftp::server` を用い、`127.0.0.1:0` で待ち受ける。
//! - 一時 Ed25519 ホスト鍵を毎回インプロセス生成し、公開鍵認証・exec・SFTP・ポートフォワードを模擬する。

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use nexum_remote::public_key_sha256_fingerprint;
use russh::keys::{Algorithm, PrivateKey, PublicKey};
use russh::server::{self, Auth, ChannelOpenHandle, Config, Msg, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId};
use russh_sftp::protocol::{
    Attrs, Data, File, FileAttributes, Handle, Name, OpenFlags, SftpHandle, SftpString, Status,
    StatusCode, Version,
};
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

/// インプロセス `MockSshSftpServer` の起動ハンドル。
pub struct MockSshSftpServer {
    pub addr: SocketAddr,
    pub host_fingerprint_sha256: String,
    cancel: CancellationToken,
}

impl MockSshSftpServer {
    /// 許可するクライアント公開鍵と SFTP サンドボックスディレクトリを指定して起動する。
    pub async fn start(authorized_keys: Vec<PublicKey>, sandbox_root: PathBuf) -> Self {
        let host_key = PrivateKey::random(&mut russh::keys::key::safe_rng(), Algorithm::Ed25519)
            .expect("generate ephemeral ed25519 host key");
        let host_fingerprint_sha256 = public_key_sha256_fingerprint(host_key.public_key());

        let config = Arc::new(Config {
            auth_rejection_time: Duration::from_millis(10),
            auth_rejection_time_initial: Some(Duration::from_millis(0)),
            keys: vec![host_key],
            inactivity_timeout: Some(Duration::from_secs(60)),
            ..Default::default()
        });

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock ssh server");
        let addr = listener.local_addr().expect("mock ssh local_addr");
        let cancel = CancellationToken::new();
        let loop_cancel = cancel.clone();
        let authorized_keys = Arc::new(authorized_keys);
        let root = sandbox_root.clone();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = loop_cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else {
                            break;
                        };
                        let _ = stream.set_nodelay(true);
                        let cfg = Arc::clone(&config);
                        let handler = MockSshHandler {
                            authorized_keys: Arc::clone(&authorized_keys),
                            sandbox_root: root.clone(),
                            channels: HashMap::new(),
                        };
                        tokio::spawn(async move {
                            let _ = server::run_stream(cfg, stream, handler).await;
                        });
                    }
                }
            }
        });

        Self {
            addr,
            host_fingerprint_sha256,
            cancel,
        }
    }
}

impl Drop for MockSshSftpServer {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

struct MockSshHandler {
    authorized_keys: Arc<Vec<PublicKey>>,
    sandbox_root: PathBuf,
    channels: HashMap<ChannelId, Channel<Msg>>,
}

impl server::Handler for MockSshHandler {
    type Error = russh::Error;

    async fn auth_publickey(
        &mut self,
        _user: &str,
        key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        let offered = key.public_key;
        if self.authorized_keys.iter().any(|k| k == offered) {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels.insert(channel.id(), channel);
        let _ = reply.accept().await;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel_id: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let Some(channel) = self.channels.remove(&channel_id) else {
            session.channel_failure(channel_id)?;
            return Ok(());
        };
        session.channel_success(channel_id)?;

        let command = String::from_utf8_lossy(data).into_owned();
        tokio::spawn(async move {
            let trimmed = command.trim();
            if let Some(rest) = trimmed.strip_prefix("sleep ") {
                let secs: u64 = rest.trim().parse().unwrap_or(10);
                let _ = channel.data(&b"sleeping\n"[..]).await;
                tokio::time::sleep(Duration::from_secs(secs)).await;
                let _ = channel.data(&b"awake\n"[..]).await;
                let _ = channel.exit_status(0).await;
                let _ = channel.eof().await;
                let _ = channel.close().await;
            } else if trimmed == "stderr_test" {
                let _ = channel.data(&b"stdout-ok\n"[..]).await;
                let _ = channel.extended_data(1, &b"stderr-warn\n"[..]).await;
                let _ = channel.exit_status(42).await;
                let _ = channel.eof().await;
                let _ = channel.close().await;
            } else if let Some(msg) = trimmed.strip_prefix("echo ") {
                let out = format!("{msg}\n");
                let _ = channel.data(out.as_bytes()).await;
                let _ = channel.exit_status(0).await;
                let _ = channel.eof().await;
                let _ = channel.close().await;
            } else {
                let out = format!("exec:{trimmed}\n");
                let _ = channel.data(out.as_bytes()).await;
                let _ = channel.exit_status(0).await;
                let _ = channel.eof().await;
                let _ = channel.close().await;
            }
        });

        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel_id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if name != "sftp" {
            session.channel_failure(channel_id)?;
            return Ok(());
        }
        let Some(channel) = self.channels.remove(&channel_id) else {
            session.channel_failure(channel_id)?;
            return Ok(());
        };
        session.channel_success(channel_id)?;

        let sftp_handler = SandboxSftpHandler::new(self.sandbox_root.clone());
        russh_sftp::server::run(channel.into_stream(), sftp_handler).await;
        Ok(())
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host_to_connect: &str,
        port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let target_host = host_to_connect.to_owned();
        let target_port = port_to_connect as u16;
        let _ = reply.accept().await;

        tokio::spawn(async move {
            let Ok(mut upstream) = TcpStream::connect((target_host.as_str(), target_port)).await
            else {
                let _ = channel.close().await;
                return;
            };
            let _ = upstream.set_nodelay(true);
            let mut ssh_stream = channel.into_stream();
            let _ = copy_bidirectional(&mut ssh_stream, &mut upstream).await;
        });

        Ok(())
    }
}

// ---------------------------------------------------------------------------
// サンドボックス SFTP サーバー実装 (`russh_sftp::server::Handler`)
// ---------------------------------------------------------------------------

struct OpenFileEntry {
    file: fs::File,
    path: PathBuf,
}

struct OpenDirEntry {
    entries: Vec<File>,
    sent: bool,
}

struct SandboxSftpHandler {
    root: PathBuf,
    next_id: u64,
    open_files: HashMap<Vec<u8>, OpenFileEntry>,
    open_dirs: HashMap<Vec<u8>, OpenDirEntry>,
}

impl SandboxSftpHandler {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            next_id: 1,
            open_files: HashMap::new(),
            open_dirs: HashMap::new(),
        }
    }

    fn alloc_handle(&mut self) -> SftpHandle {
        let id = self.next_id;
        self.next_id += 1;
        SftpHandle::from(format!("h-{id}"))
    }

    fn resolve_path(&self, raw: &str) -> Result<PathBuf, StatusCode> {
        let trimmed = raw.trim_start_matches('/');
        let mut resolved = self.root.clone();
        for comp in Path::new(trimmed).components() {
            match comp {
                Component::Normal(part) => resolved.push(part),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(StatusCode::PermissionDenied);
                }
            }
        }
        Ok(resolved)
    }

    fn metadata_to_attrs(meta: &fs::Metadata) -> FileAttributes {
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as u32);
        let permissions = if meta.is_dir() {
            0o040755
        } else if meta.is_file() {
            0o100644
        } else {
            0o100600
        };
        FileAttributes {
            size: Some(meta.len()),
            uid: Some(0),
            user: None,
            gid: Some(0),
            group: None,
            permissions: Some(permissions),
            atime: mtime,
            mtime,
        }
    }
}

impl russh_sftp::server::Handler for SandboxSftpHandler {
    type Error = StatusCode;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }

    async fn init(
        &mut self,
        _version: u32,
        _extensions: HashMap<String, String>,
    ) -> Result<Version, Self::Error> {
        Ok(Version::new())
    }

    async fn open(
        &mut self,
        id: u32,
        filename: SftpString,
        pflags: OpenFlags,
        _attrs: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        let path = self.resolve_path(&filename)?;
        let mut opts = OpenOptions::new();
        opts.read(pflags.contains(OpenFlags::READ));
        opts.write(pflags.contains(OpenFlags::WRITE));
        opts.create(pflags.contains(OpenFlags::CREATE));
        opts.truncate(pflags.contains(OpenFlags::TRUNCATE));
        opts.append(pflags.contains(OpenFlags::APPEND));
        let file = opts.open(&path).map_err(|_| StatusCode::NoSuchFile)?;
        let handle = self.alloc_handle();
        let key = handle.as_bytes().to_vec();
        self.open_files.insert(key, OpenFileEntry { file, path });
        Ok(Handle { id, handle })
    }

    async fn close(&mut self, id: u32, handle: SftpHandle) -> Result<Status, Self::Error> {
        let key = handle.as_bytes();
        self.open_files.remove(key);
        self.open_dirs.remove(key);
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: "ok".to_owned(),
            language_tag: "en-US".to_owned(),
        })
    }

    async fn read(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
        let entry = self
            .open_files
            .get_mut(handle.as_bytes())
            .ok_or(StatusCode::Failure)?;
        entry
            .file
            .seek(SeekFrom::Start(offset))
            .map_err(|_| StatusCode::Failure)?;
        let mut buf = vec![0u8; len.min(64 * 1024) as usize];
        let n = entry.file.read(&mut buf).map_err(|_| StatusCode::Failure)?;
        if n == 0 {
            return Err(StatusCode::Eof);
        }
        buf.truncate(n);
        Ok(Data { id, data: buf })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, Self::Error> {
        let entry = self
            .open_files
            .get_mut(handle.as_bytes())
            .ok_or(StatusCode::Failure)?;
        entry
            .file
            .seek(SeekFrom::Start(offset))
            .map_err(|_| StatusCode::Failure)?;
        entry
            .file
            .write_all(&data)
            .map_err(|_| StatusCode::Failure)?;
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: "ok".to_owned(),
            language_tag: "en-US".to_owned(),
        })
    }

    async fn stat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
        let resolved = self.resolve_path(&path)?;
        let meta = fs::metadata(&resolved).map_err(|_| StatusCode::NoSuchFile)?;
        Ok(Attrs {
            id,
            attrs: Self::metadata_to_attrs(&meta),
        })
    }

    async fn lstat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
        let resolved = self.resolve_path(&path)?;
        let meta = fs::symlink_metadata(&resolved).map_err(|_| StatusCode::NoSuchFile)?;
        Ok(Attrs {
            id,
            attrs: Self::metadata_to_attrs(&meta),
        })
    }

    async fn fstat(&mut self, id: u32, handle: SftpHandle) -> Result<Attrs, Self::Error> {
        let entry = self
            .open_files
            .get(handle.as_bytes())
            .ok_or(StatusCode::Failure)?;
        let meta = fs::metadata(&entry.path).map_err(|_| StatusCode::NoSuchFile)?;
        Ok(Attrs {
            id,
            attrs: Self::metadata_to_attrs(&meta),
        })
    }

    async fn opendir(&mut self, id: u32, path: SftpString) -> Result<Handle, Self::Error> {
        let resolved = self.resolve_path(&path)?;
        let rd = fs::read_dir(&resolved).map_err(|_| StatusCode::NoSuchFile)?;
        let mut entries = Vec::new();
        for item in rd {
            let Ok(dir_entry) = item else { continue };
            let name = dir_entry.file_name().to_string_lossy().into_owned();
            let Ok(meta) = dir_entry.metadata() else {
                continue;
            };
            entries.push(File::new(name, Self::metadata_to_attrs(&meta)));
        }
        let handle = self.alloc_handle();
        let key = handle.as_bytes().to_vec();
        self.open_dirs.insert(
            key,
            OpenDirEntry {
                entries,
                sent: false,
            },
        );
        Ok(Handle { id, handle })
    }

    async fn readdir(&mut self, id: u32, handle: SftpHandle) -> Result<Name, Self::Error> {
        let entry = self
            .open_dirs
            .get_mut(handle.as_bytes())
            .ok_or(StatusCode::Failure)?;
        if entry.sent {
            return Err(StatusCode::Eof);
        }
        entry.sent = true;
        Ok(Name {
            id,
            files: entry.entries.clone(),
        })
    }

    async fn mkdir(
        &mut self,
        id: u32,
        path: SftpString,
        _attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        let resolved = self.resolve_path(&path)?;
        fs::create_dir(&resolved).map_err(|_| StatusCode::Failure)?;
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: "ok".to_owned(),
            language_tag: "en-US".to_owned(),
        })
    }

    async fn rmdir(&mut self, id: u32, path: SftpString) -> Result<Status, Self::Error> {
        let resolved = self.resolve_path(&path)?;
        fs::remove_dir(&resolved).map_err(|_| StatusCode::Failure)?;
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: "ok".to_owned(),
            language_tag: "en-US".to_owned(),
        })
    }

    async fn remove(&mut self, id: u32, filename: SftpString) -> Result<Status, Self::Error> {
        let resolved = self.resolve_path(&filename)?;
        fs::remove_file(&resolved).map_err(|_| StatusCode::NoSuchFile)?;
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: "ok".to_owned(),
            language_tag: "en-US".to_owned(),
        })
    }

    async fn rename(
        &mut self,
        id: u32,
        oldpath: SftpString,
        newpath: SftpString,
    ) -> Result<Status, Self::Error> {
        let old_res = self.resolve_path(&oldpath)?;
        let new_res = self.resolve_path(&newpath)?;
        fs::rename(&old_res, &new_res).map_err(|_| StatusCode::Failure)?;
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: "ok".to_owned(),
            language_tag: "en-US".to_owned(),
        })
    }

    async fn realpath(&mut self, id: u32, path: SftpString) -> Result<Name, Self::Error> {
        let raw = path.as_str();
        let normalized = if raw.is_empty() || raw == "." {
            "/".to_owned()
        } else if raw.starts_with('/') {
            raw.to_owned()
        } else {
            format!("/{raw}")
        };
        Ok(Name {
            id,
            files: vec![File::dummy(normalized)],
        })
    }
}
