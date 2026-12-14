//! A small SFTP client (protocol version 3, the one OpenSSH speaks), for
//! browsing the server's files and copying files both ways.
//!
//! It runs over any byte stream; in Oxterm that's an SSH channel with the
//! "sftp" subsystem, opened with [`open`]. Requests and replies are matched
//! by id, and file copies keep several reads or writes in flight at once so
//! a slow round trip doesn't slow the copy down.
//!
//! Reference: draft-ietf-secsh-filexfer-02, which OpenSSH implements.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use anyhow::{Context, Result, anyhow, bail};
use russh::client::{self, Handle};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt};

use crate::ssh::Client;

// Packet types.
const INIT: u8 = 1;
const VERSION: u8 = 2;
const OPEN: u8 = 3;
const CLOSE: u8 = 4;
const READ: u8 = 5;
const WRITE: u8 = 6;
const OPENDIR: u8 = 11;
const READDIR: u8 = 12;
const REMOVE: u8 = 13;
const MKDIR: u8 = 14;
const RMDIR: u8 = 15;
const REALPATH: u8 = 16;
const STAT: u8 = 17;
const RENAME: u8 = 18;
const STATUS: u8 = 101;
const HANDLE: u8 = 102;
const DATA: u8 = 103;
const NAME: u8 = 104;
const ATTRS: u8 = 105;

// Status codes.
const OK: u32 = 0;
const EOF: u32 = 1;

// Open flags.
const FLAG_READ: u32 = 0x01;
const FLAG_WRITE: u32 = 0x02;
const FLAG_CREATE: u32 = 0x08;
const FLAG_TRUNCATE: u32 = 0x10;

// Attribute flags.
const ATTR_SIZE: u32 = 0x01;
const ATTR_UIDGID: u32 = 0x02;
const ATTR_PERMISSIONS: u32 = 0x04;
const ATTR_ACMODTIME: u32 = 0x08;
const ATTR_EXTENDED: u32 = 0x8000_0000;

/// Bytes per read or write request. OpenSSH accepts up to 255 KiB, but
/// 32 KiB is what every server must accept.
const CHUNK: u32 = 32 * 1024;
/// Requests kept in flight during a copy.
const IN_FLIGHT: usize = 32;
/// A reply bigger than this is treated as a broken stream.
const MAX_PACKET: u32 = 256 * 1024;

/// Open an SFTP session on a logged-in SSH connection.
pub async fn open(session: &Handle<Client>) -> Result<Sftp<russh::ChannelStream<client::Msg>>> {
    let channel = session
        .channel_open_session()
        .await
        .context("could not open a channel for file transfer")?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .context("could not start SFTP")?;
    Sftp::new(channel.into_stream())
        .await
        .context("the server doesn't offer file transfer (SFTP)")
}

/// File details, as far as the server sent them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Attrs {
    pub size: Option<u64>,
    pub permissions: Option<u32>,
    /// Seconds since 1970.
    pub modified: Option<u32>,
}

impl Attrs {
    fn file_type(&self) -> u32 {
        self.permissions.unwrap_or(0) & 0o170_000
    }

    pub fn is_dir(&self) -> bool {
        self.file_type() == 0o040_000
    }

    pub fn is_symlink(&self) -> bool {
        self.file_type() == 0o120_000
    }
}

/// One item in a folder listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub attrs: Attrs,
}

/// A copy in progress, shared with the interface for its progress bar.
#[derive(Default)]
pub struct Progress {
    pub done: AtomicU64,
    /// The file's size, when known; 0 when not.
    pub total: AtomicU64,
    /// Set by the interface to stop the copy.
    pub cancel: AtomicBool,
}

impl Progress {
    fn add(&self, bytes: usize) {
        self.done.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

pub struct Sftp<S> {
    io: S,
    next_id: u32,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Sftp<S> {
    /// Say hello: send INIT and read the server's VERSION.
    pub async fn new(io: S) -> Result<Self> {
        let mut sftp = Self { io, next_id: 0 };
        let mut packet = Vec::new();
        put_u32(&mut packet, 5);
        packet.push(INIT);
        put_u32(&mut packet, 3);
        sftp.io.write_all(&packet).await?;
        sftp.io.flush().await?;
        let (kind, body) = sftp.read_packet().await?;
        if kind != VERSION {
            bail!("unexpected reply to INIT");
        }
        let version = Reader::new(&body).u32()?;
        if version < 3 {
            bail!("the server speaks SFTP version {version}; version 3 is needed");
        }
        Ok(sftp)
    }

    // ------------------------------------------------------------ packets

    async fn read_packet(&mut self) -> Result<(u8, Vec<u8>)> {
        let len = self
            .io
            .read_u32()
            .await
            .context("the file transfer channel closed")?;
        if len == 0 || len > MAX_PACKET {
            bail!("bad SFTP packet length {len}");
        }
        let kind = self.io.read_u8().await?;
        let mut body = vec![0; len as usize - 1];
        self.io.read_exact(&mut body).await?;
        Ok((kind, body))
    }

    /// Send a request; returns its id.
    async fn send(&mut self, kind: u8, body: &[u8]) -> Result<u32> {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let mut packet = Vec::with_capacity(body.len() + 9);
        put_u32(&mut packet, body.len() as u32 + 5);
        packet.push(kind);
        put_u32(&mut packet, id);
        packet.extend_from_slice(body);
        self.io.write_all(&packet).await?;
        self.io.flush().await?;
        Ok(id)
    }

    /// Read one reply: its type, request id and the rest.
    async fn reply(&mut self) -> Result<(u8, u32, Vec<u8>)> {
        let (kind, body) = self.read_packet().await?;
        let mut r = Reader::new(&body);
        let id = r.u32()?;
        Ok((kind, id, r.rest().to_vec()))
    }

    /// Send a request and wait for its reply.
    async fn call(&mut self, kind: u8, body: &[u8]) -> Result<(u8, Vec<u8>)> {
        let id = self.send(kind, body).await?;
        let (kind, reply_id, rest) = self.reply().await?;
        if reply_id != id {
            bail!("SFTP reply out of order");
        }
        Ok((kind, rest))
    }

    /// A request answered by a plain status.
    async fn call_status(&mut self, kind: u8, body: &[u8]) -> Result<()> {
        let (reply, rest) = self.call(kind, body).await?;
        expect_ok(reply, &rest)
    }

    async fn call_handle(&mut self, kind: u8, body: &[u8]) -> Result<Vec<u8>> {
        match self.call(kind, body).await? {
            (HANDLE, rest) => Reader::new(&rest).string(),
            (STATUS, rest) => Err(status_error(&rest)),
            _ => bail!("unexpected SFTP reply"),
        }
    }

    async fn close(&mut self, handle: &[u8]) -> Result<()> {
        self.call_status(CLOSE, &string_body(handle)).await
    }

    // ----------------------------------------------------------- requests

    /// The absolute form of `path`; `"."` gives the home folder.
    pub async fn realpath(&mut self, path: &str) -> Result<String> {
        match self.call(REALPATH, &string_body(path.as_bytes())).await? {
            (NAME, rest) => {
                let mut r = Reader::new(&rest);
                if r.u32()? == 0 {
                    bail!("the server returned no path");
                }
                Ok(String::from_utf8_lossy(&r.string()?).into_owned())
            }
            (STATUS, rest) => Err(status_error(&rest)),
            _ => bail!("unexpected SFTP reply"),
        }
    }

    /// Details of `path`, following symbolic links.
    pub async fn stat(&mut self, path: &str) -> Result<Attrs> {
        match self.call(STAT, &string_body(path.as_bytes())).await? {
            (ATTRS, rest) => Reader::new(&rest).attrs(),
            (STATUS, rest) => Err(status_error(&rest)),
            _ => bail!("unexpected SFTP reply"),
        }
    }

    /// The contents of a folder, without "." and "..".
    pub async fn list(&mut self, path: &str) -> Result<Vec<Entry>> {
        let handle = self
            .call_handle(OPENDIR, &string_body(path.as_bytes()))
            .await?;
        let mut entries = Vec::new();
        let result = loop {
            match self.call(READDIR, &string_body(&handle)).await {
                Ok((NAME, rest)) => {
                    let mut r = Reader::new(&rest);
                    let count = r.u32()?;
                    for _ in 0..count {
                        let name = String::from_utf8_lossy(&r.string()?).into_owned();
                        let _long_name = r.string()?;
                        let attrs = r.attrs()?;
                        if name != "." && name != ".." {
                            entries.push(Entry { name, attrs });
                        }
                    }
                }
                Ok((STATUS, rest)) if status_code(&rest) == Some(EOF) => break Ok(()),
                Ok((STATUS, rest)) => break Err(status_error(&rest)),
                Ok(_) => break Err(anyhow!("unexpected SFTP reply")),
                Err(e) => break Err(e),
            }
        };
        let _ = self.close(&handle).await;
        result.map(|()| entries)
    }

    pub async fn mkdir(&mut self, path: &str) -> Result<()> {
        let mut body = string_body(path.as_bytes());
        put_u32(&mut body, 0); // no attributes
        self.call_status(MKDIR, &body).await
    }

    pub async fn remove(&mut self, path: &str) -> Result<()> {
        self.call_status(REMOVE, &string_body(path.as_bytes()))
            .await
    }

    /// Remove an empty folder.
    pub async fn rmdir(&mut self, path: &str) -> Result<()> {
        self.call_status(RMDIR, &string_body(path.as_bytes())).await
    }

    pub async fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        let mut body = string_body(from.as_bytes());
        put_string(&mut body, to.as_bytes());
        self.call_status(RENAME, &body).await
    }

    async fn open(&mut self, path: &str, flags: u32) -> Result<Vec<u8>> {
        let mut body = string_body(path.as_bytes());
        put_u32(&mut body, flags);
        put_u32(&mut body, 0); // no attributes
        self.call_handle(OPEN, &body).await
    }

    // -------------------------------------------------------------- copies

    /// Copy the local file `local` to `remote`, replacing it if it exists.
    pub async fn upload(&mut self, local: &Path, remote: &str, progress: &Progress) -> Result<()> {
        let mut file = tokio::fs::File::open(local)
            .await
            .with_context(|| format!("could not open {}", local.display()))?;
        if let Ok(meta) = file.metadata().await {
            progress.total.store(meta.len(), Ordering::Relaxed);
        }
        let handle = self
            .open(remote, FLAG_WRITE | FLAG_CREATE | FLAG_TRUNCATE)
            .await
            .with_context(|| format!("could not create {remote}"))?;

        let mut sizes: HashMap<u32, usize> = HashMap::new();
        let mut offset = 0u64;
        let mut end = false;
        let mut failure = None;
        let mut buf = vec![0u8; CHUNK as usize];
        loop {
            while failure.is_none() && !end && sizes.len() < IN_FLIGHT {
                if progress.cancelled() {
                    failure = Some(anyhow!("cancelled"));
                    break;
                }
                let n = read_full(&mut file, &mut buf).await?;
                if n == 0 {
                    end = true;
                    break;
                }
                let mut body = string_body(&handle);
                put_u64(&mut body, offset);
                put_string(&mut body, &buf[..n]);
                let id = self.send(WRITE, &body).await?;
                sizes.insert(id, n);
                offset += n as u64;
            }
            if sizes.is_empty() {
                break;
            }
            // Collect a reply, even after a failure, so none is left unread.
            let (kind, id, rest) = self.reply().await?;
            let Some(n) = sizes.remove(&id) else {
                bail!("SFTP reply out of order");
            };
            match expect_ok(kind, &rest) {
                Ok(()) => progress.add(n),
                Err(e) => {
                    failure.get_or_insert(e);
                }
            }
        }
        let closed = self.close(&handle).await;
        if let Some(e) = failure {
            return Err(e);
        }
        closed
    }

    /// Copy `remote` to the local file `local`. It's written to
    /// `local` + ".part" first and renamed when complete, so a cancelled or
    /// failed copy never leaves a half-written file under the real name.
    pub async fn download(
        &mut self,
        remote: &str,
        local: &Path,
        progress: &Progress,
    ) -> Result<()> {
        if let Ok(attrs) = self.stat(remote).await
            && let Some(size) = attrs.size
        {
            progress.total.store(size, Ordering::Relaxed);
        }
        let handle = self
            .open(remote, FLAG_READ)
            .await
            .with_context(|| format!("could not open {remote}"))?;
        let mut part = local.as_os_str().to_owned();
        part.push(".part");
        let part = std::path::PathBuf::from(part);
        let mut file = match tokio::fs::File::create(&part).await {
            Ok(f) => f,
            Err(e) => {
                let _ = self.close(&handle).await;
                return Err(e).with_context(|| format!("could not create {}", part.display()));
            }
        };

        // Request id -> (offset, length asked for).
        let mut pending: HashMap<u32, (u64, u32)> = HashMap::new();
        let mut next = 0u64;
        // The lowest offset the server answered "end of file" for. Replies
        // can still bring data from before it (short reads), so it only
        // stops new requests at or past it.
        let mut eof_at: Option<u64> = None;
        let mut failure = None;
        loop {
            while failure.is_none() && eof_at.is_none() && pending.len() < IN_FLIGHT {
                if progress.cancelled() {
                    failure = Some(anyhow!("cancelled"));
                    break;
                }
                let id = self.send(READ, &read_body(&handle, next, CHUNK)).await?;
                pending.insert(id, (next, CHUNK));
                next += u64::from(CHUNK);
            }
            if pending.is_empty() {
                break;
            }
            let (kind, id, rest) = self.reply().await?;
            let Some((offset, asked)) = pending.remove(&id) else {
                bail!("SFTP reply out of order");
            };
            match kind {
                DATA => {
                    let data = Reader::new(&rest).string()?;
                    if failure.is_some() {
                        continue;
                    }
                    file.seek(std::io::SeekFrom::Start(offset)).await?;
                    file.write_all(&data).await?;
                    progress.add(data.len());
                    // A short read: ask for the rest of this piece, unless
                    // that is already known to be past the end.
                    let got = data.len() as u32;
                    let at = offset + u64::from(got);
                    if got > 0 && got < asked && eof_at.is_none_or(|e| at < e) {
                        let id = self
                            .send(READ, &read_body(&handle, at, asked - got))
                            .await?;
                        pending.insert(id, (at, asked - got));
                    }
                }
                STATUS if status_code(&rest) == Some(EOF) => {
                    eof_at = Some(eof_at.map_or(offset, |e| e.min(offset)));
                }
                STATUS => {
                    failure.get_or_insert(status_error(&rest));
                }
                _ => {
                    failure.get_or_insert(anyhow!("unexpected SFTP reply"));
                }
            }
        }
        let _ = self.close(&handle).await;
        if let Some(e) = failure {
            drop(file);
            let _ = tokio::fs::remove_file(&part).await;
            return Err(e);
        }
        file.flush().await?;
        file.sync_all().await.ok();
        drop(file);
        // Replace an existing file, as the save dialog already confirmed.
        let _ = tokio::fs::remove_file(local).await;
        tokio::fs::rename(&part, local)
            .await
            .with_context(|| format!("could not save {}", local.display()))
    }
}

/// Join a remote folder and a name with `/`.
pub fn join(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// The folder above `path`, or `None` at the root.
pub fn parent(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    Some(match trimmed.rfind('/') {
        Some(0) => "/".to_string(),
        Some(i) => trimmed[..i].to_string(),
        None => ".".to_string(),
    })
}

/// Fill `buf` as far as the file allows; 0 means the end.
async fn read_full(file: &mut tokio::fs::File, buf: &mut [u8]) -> Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]).await? {
            0 => break,
            n => filled += n,
        }
    }
    Ok(filled)
}

fn read_body(handle: &[u8], offset: u64, len: u32) -> Vec<u8> {
    let mut body = string_body(handle);
    put_u64(&mut body, offset);
    put_u32(&mut body, len);
    body
}

fn expect_ok(kind: u8, rest: &[u8]) -> Result<()> {
    match kind {
        STATUS if status_code(rest) == Some(OK) => Ok(()),
        STATUS => Err(status_error(rest)),
        _ => bail!("unexpected SFTP reply"),
    }
}

fn status_code(rest: &[u8]) -> Option<u32> {
    Reader::new(rest).u32().ok()
}

/// A STATUS reply as an error people can read.
fn status_error(rest: &[u8]) -> anyhow::Error {
    let mut r = Reader::new(rest);
    let code = r.u32().unwrap_or(4);
    let message = r
        .string()
        .map(|m| String::from_utf8_lossy(&m).trim().to_string())
        .unwrap_or_default();
    let meaning = match code {
        EOF => "end of file",
        2 => "no such file or folder",
        3 => "permission denied",
        5 => "bad message",
        6 | 7 => "the connection was lost",
        8 => "not supported by the server",
        _ => "the operation failed",
    };
    // The server's own message is often more precise (e.g. "Directory not
    // empty"); show it when it adds something.
    if message.is_empty() || message.eq_ignore_ascii_case(meaning) {
        anyhow!("{meaning}")
    } else {
        anyhow!("{meaning} ({message})")
    }
}

// ------------------------------------------------------------ wire format

fn put_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_be_bytes());
}

fn put_u64(buf: &mut Vec<u8>, v: u64) {
    buf.extend_from_slice(&v.to_be_bytes());
}

fn put_string(buf: &mut Vec<u8>, s: &[u8]) {
    put_u32(buf, s.len() as u32);
    buf.extend_from_slice(s);
}

fn string_body(s: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(s.len() + 4);
    put_string(&mut body, s);
    body
}

struct Reader<'a> {
    data: &'a [u8],
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.data.len() < n {
            bail!("truncated SFTP packet");
        }
        let (head, tail) = self.data.split_at(n);
        self.data = tail;
        Ok(head)
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn string(&mut self) -> Result<Vec<u8>> {
        let len = self.u32()? as usize;
        Ok(self.take(len)?.to_vec())
    }

    fn rest(&self) -> &'a [u8] {
        self.data
    }

    fn attrs(&mut self) -> Result<Attrs> {
        let flags = self.u32()?;
        let mut attrs = Attrs::default();
        if flags & ATTR_SIZE != 0 {
            attrs.size = Some(self.u64()?);
        }
        if flags & ATTR_UIDGID != 0 {
            self.take(8)?;
        }
        if flags & ATTR_PERMISSIONS != 0 {
            attrs.permissions = Some(self.u32()?);
        }
        if flags & ATTR_ACMODTIME != 0 {
            let _accessed = self.u32()?;
            attrs.modified = Some(self.u32()?);
        }
        if flags & ATTR_EXTENDED != 0 {
            for _ in 0..self.u32()? {
                self.string()?;
                self.string()?;
            }
        }
        Ok(attrs)
    }
}

/// Shared progress for one copy, handed to the interface.
pub type SharedProgress = Arc<Progress>;

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::DuplexStream;

    #[test]
    fn remote_paths() {
        assert_eq!(join("/home/ann", "x.txt"), "/home/ann/x.txt");
        assert_eq!(join("/", "etc"), "/etc");
        assert_eq!(parent("/home/ann"), Some("/home".into()));
        assert_eq!(parent("/home/ann/"), Some("/home".into()));
        assert_eq!(parent("/home"), Some("/".into()));
        assert_eq!(parent("/"), None);
    }

    /// A tiny in-memory SFTP server: one folder of files, enough to test
    /// listings and copies. Reads return at most 10000 bytes, to exercise
    /// short reads.
    async fn fake_server(mut io: DuplexStream, mut files: HashMap<String, Vec<u8>>) {
        async fn packet(io: &mut DuplexStream) -> Option<(u8, Vec<u8>)> {
            let len = io.read_u32().await.ok()?;
            let kind = io.read_u8().await.ok()?;
            let mut body = vec![0; len as usize - 1];
            io.read_exact(&mut body).await.ok()?;
            Some((kind, body))
        }
        async fn send(io: &mut DuplexStream, kind: u8, id: u32, rest: &[u8]) {
            let mut p = Vec::new();
            put_u32(&mut p, rest.len() as u32 + 5);
            p.push(kind);
            put_u32(&mut p, id);
            p.extend_from_slice(rest);
            io.write_all(&p).await.unwrap();
        }
        fn status(code: u32) -> Vec<u8> {
            let mut s = Vec::new();
            put_u32(&mut s, code);
            put_string(&mut s, b"");
            put_string(&mut s, b"");
            s
        }

        let (kind, _) = packet(&mut io).await.unwrap();
        assert_eq!(kind, INIT);
        let mut v = Vec::new();
        put_u32(&mut v, 5);
        v.push(VERSION);
        put_u32(&mut v, 3);
        io.write_all(&v).await.unwrap();

        let mut listed = false;
        while let Some((kind, body)) = packet(&mut io).await {
            let mut r = Reader::new(&body);
            let id = r.u32().unwrap();
            match kind {
                OPEN => {
                    let name = String::from_utf8(r.string().unwrap()).unwrap();
                    let flags = r.u32().unwrap();
                    if flags & FLAG_CREATE != 0 {
                        files.insert(name.clone(), Vec::new());
                    } else if !files.contains_key(&name) {
                        send(&mut io, STATUS, id, &status(2)).await;
                        continue;
                    }
                    send(&mut io, HANDLE, id, &string_body(name.as_bytes())).await;
                }
                WRITE => {
                    let name = String::from_utf8(r.string().unwrap()).unwrap();
                    let offset = r.u64().unwrap() as usize;
                    let data = r.string().unwrap();
                    let file = files.get_mut(&name).unwrap();
                    if file.len() < offset + data.len() {
                        file.resize(offset + data.len(), 0);
                    }
                    file[offset..offset + data.len()].copy_from_slice(&data);
                    send(&mut io, STATUS, id, &status(OK)).await;
                }
                READ => {
                    let name = String::from_utf8(r.string().unwrap()).unwrap();
                    let offset = r.u64().unwrap() as usize;
                    let len = (r.u32().unwrap() as usize).min(10_000);
                    let file = &files[&name];
                    if offset >= file.len() {
                        send(&mut io, STATUS, id, &status(EOF)).await;
                    } else {
                        let end = (offset + len).min(file.len());
                        send(&mut io, DATA, id, &string_body(&file[offset..end])).await;
                    }
                }
                STAT => {
                    let name = String::from_utf8(r.string().unwrap()).unwrap();
                    let Some(file) = files.get(&name) else {
                        send(&mut io, STATUS, id, &status(2)).await;
                        continue;
                    };
                    let mut a = Vec::new();
                    put_u32(&mut a, ATTR_SIZE);
                    put_u64(&mut a, file.len() as u64);
                    send(&mut io, ATTRS, id, &a).await;
                }
                OPENDIR => {
                    listed = false;
                    send(&mut io, HANDLE, id, &string_body(b"dir")).await;
                }
                READDIR if listed => send(&mut io, STATUS, id, &status(EOF)).await,
                READDIR => {
                    listed = true;
                    let mut n = Vec::new();
                    put_u32(&mut n, files.len() as u32 + 1);
                    for name in [".".to_string()].iter().chain(files.keys()) {
                        put_string(&mut n, name.as_bytes());
                        put_string(&mut n, b"");
                        put_u32(&mut n, ATTR_PERMISSIONS);
                        put_u32(&mut n, 0o100_644);
                    }
                    send(&mut io, NAME, id, &n).await;
                }
                CLOSE => send(&mut io, STATUS, id, &status(OK)).await,
                _ => send(&mut io, STATUS, id, &status(8)).await,
            }
        }
    }

    #[tokio::test]
    async fn copies_both_ways_and_lists() {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let original: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let files = HashMap::from([("remote.bin".to_string(), original.clone())]);
        tokio::spawn(fake_server(server, files));

        let mut sftp = Sftp::new(client).await.unwrap();
        let dir = tempfile::tempdir().unwrap();

        // Download, with short reads along the way.
        let local = dir.path().join("copy.bin");
        let progress = Progress::default();
        sftp.download("remote.bin", &local, &progress)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&local).unwrap(), original);
        assert_eq!(progress.done.load(Ordering::Relaxed), original.len() as u64);
        assert!(!dir.path().join("copy.bin.part").exists());

        // Upload it back under another name, then list.
        let progress = Progress::default();
        sftp.upload(&local, "again.bin", &progress).await.unwrap();
        assert_eq!(
            progress.total.load(Ordering::Relaxed),
            original.len() as u64
        );
        let back = dir.path().join("back.bin");
        sftp.download("again.bin", &back, &Progress::default())
            .await
            .unwrap();
        assert_eq!(std::fs::read(&back).unwrap(), original);

        let mut names: Vec<String> = sftp
            .list(".")
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        names.sort();
        assert_eq!(names, ["again.bin", "remote.bin"]);

        // A missing file is a readable error, and no .part file is left.
        let missing = dir.path().join("missing");
        let err = sftp
            .download("nope", &missing, &Progress::default())
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("no such file"), "{err:#}");
    }

    #[tokio::test]
    async fn empty_files_copy() {
        let (client, server) = tokio::io::duplex(4096);
        tokio::spawn(fake_server(
            server,
            HashMap::from([("empty".to_string(), Vec::new())]),
        ));
        let mut sftp = Sftp::new(client).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("empty");
        sftp.download("empty", &local, &Progress::default())
            .await
            .unwrap();
        assert_eq!(std::fs::read(&local).unwrap(), b"");
        sftp.upload(&local, "empty2", &Progress::default())
            .await
            .unwrap();
    }
}
