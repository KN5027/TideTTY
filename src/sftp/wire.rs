//! SFTP v3 on an already authenticated SSH subsystem (draft-ietf-secsh-filexfer-02).
//! Keep a single request in flight. A cancelled or malformed exchange leaves
//! the stream unusable, even for cleanup, because its framing may have shifted.
use super::{Entry, Error, Kind, Result};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;

const FRAME_LIMIT: usize = 1024 * 1024;
const CHUNK_LIMIT: usize = 128 * 1024;
const DIRECTORY_LIMIT: usize = 10_000;
const DIRECTORY_BYTES: usize = 4 * 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(30);
const OPEN: u8 = 3;
const CLOSE: u8 = 4;
const READ: u8 = 5;
const WRITE: u8 = 6;
const LSTAT: u8 = 7;
const OPENDIR: u8 = 11;
const READDIR: u8 = 12;
const REMOVE: u8 = 13;
const REALPATH: u8 = 16;
const RENAME: u8 = 18;
const STATUS: u8 = 101;
const HANDLE: u8 = 102;
const DATA: u8 = 103;
const NAME: u8 = 104;
const ATTRS: u8 = 105;

fn message(s: &str) -> Error {
    Error::Message(s.to_owned())
}
fn invalid() -> Error {
    message("SFTP 响应无效，已停止本次操作")
}
fn failure(code: u32) -> Error {
    match code {
        2 | 10 => Error::Missing,
        3 => message("没有访问此远程路径的权限"),
        6 | 7 => message("SFTP 连接中断"),
        8 => message("服务器不支持此 SFTP 操作"),
        11 => Error::Exists,
        _ => message("服务器未能完成 SFTP 操作"),
    }
}

fn safe_text(s: &str) -> bool {
    !s.chars().any(|c| c.is_control() || matches!(c,
        '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    ))
}
fn filename(s: &str) -> bool {
    !matches!(s, "" | "." | "..") && s.len() <= 255 && !s.contains(['/', '\\']) && safe_text(s)
}
fn check_path(s: &str) -> Result<()> {
    if s.is_empty() || s.len() > 4096 || !safe_text(s) {
        return Err(message("远程路径过长或包含不支持的字符"));
    }
    Ok(())
}

fn string(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
}
// Reserve length and request ID; both are filled when sending.
fn packet(op: u8, first: &[u8]) -> Vec<u8> {
    let mut p = vec![0; 9];
    p[4] = op;
    string(&mut p, first);
    p
}
fn path_packet(op: u8, path: &str) -> Result<Vec<u8>> {
    check_path(path)?;
    Ok(packet(op, path.as_bytes()))
}

struct Decoder<'a>(&'a [u8]);
impl<'a> Decoder<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (bytes, rest) = self.0.split_at_checked(n)?;
        self.0 = rest;
        Some(bytes)
    }
    fn number(&mut self) -> Option<u32> {
        Some(u32::from_be_bytes(self.take(4)?.try_into().ok()?))
    }
    fn string(&mut self) -> Option<&'a [u8]> {
        let n = self.number()?;
        self.take(n as usize)
    }
    fn attrs(&mut self) -> Option<(Kind, Option<u64>)> {
        let flags = self.number()?;
        if flags & !0x8000_000f != 0 {
            return None;
        }
        let size = if flags & 1 != 0 {
            Some(u64::from_be_bytes(self.take(8)?.try_into().ok()?))
        } else {
            None
        };
        if flags & 2 != 0 {
            self.take(8)?; // uid, gid
        }
        let mode = if flags & 4 != 0 { self.number()? } else { 0 };
        if flags & 8 != 0 {
            self.take(8)?; // atime, mtime
        }
        if flags & 0x8000_0000 != 0 {
            let count = self.number()? as usize;
            if count > self.0.len() / 8 {
                return None;
            }
            for _ in 0..count {
                self.string()?;
                self.string()?;
            }
        }
        let kind = match mode & 0o170000 {
            0o040000 => Kind::Directory,
            0o100000 => Kind::File,
            0o120000 => Kind::Link,
            _ => Kind::Other,
        };
        Some((kind, size))
    }
    fn name(&mut self) -> Option<(&'a [u8], Kind, Option<u64>)> {
        let name = self.string()?;
        self.string()?; // longname is display text, never a source of file metadata.
        let (kind, size) = self.attrs()?;
        Some((name, kind, size))
    }
}

pub(super) struct Client<S> {
    stream: S,
    sequence: u32,
    ready: bool,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Client<S> {
    pub(super) async fn new(stream: S) -> Result<Self> {
        let mut client = Self {
            stream,
            sequence: 0,
            ready: false,
        };
        let response = client.exchange(&[0, 0, 0, 5, 1, 0, 0, 0, 3]).await?;
        let mut d = Decoder(&response);
        if d.take(1) != Some(&[2][..]) || d.number() != Some(3) {
            return Err(message("服务器未提供 SFTP v3"));
        }
        while !d.0.is_empty() {
            d.string().ok_or_else(invalid)?;
            d.string().ok_or_else(invalid)?;
        }
        client.ready = true;
        Ok(client)
    }

    async fn exchange(&mut self, request: &[u8]) -> Result<Vec<u8>> {
        timeout(DEADLINE, async {
            let io = |_| message("SFTP 通道已中断");
            self.stream.write_all(request).await.map_err(io)?;
            self.stream.flush().await.map_err(io)?;
            let n = self.stream.read_u32().await.map_err(io)? as usize;
            if !(5..=FRAME_LIMIT).contains(&n) {
                return Err(invalid());
            }
            let mut body = vec![0; n];
            self.stream.read_exact(&mut body).await.map_err(io)?;
            Ok(body)
        })
        .await
        .map_err(|_| message("SFTP 请求超时"))?
    }

    // None is reserved for a valid EOF on READ or READDIR.
    async fn request<T>(
        &mut self,
        mut req: Vec<u8>,
        expected: u8,
        parse: impl FnOnce(&mut Decoder<'_>) -> Option<T>,
    ) -> Result<Option<T>> {
        if !self.ready {
            return Err(message("SFTP 通道已失效"));
        }
        self.ready = false;
        self.sequence = self.sequence.wrapping_add(1);
        let n = (req.len() - 4) as u32;
        req[..4].copy_from_slice(&n.to_be_bytes());
        req[5..9].copy_from_slice(&self.sequence.to_be_bytes());
        let response = self.exchange(&req).await?;
        let mut d = Decoder(&response);
        let kind = d.take(1).ok_or_else(invalid)?[0];
        if d.number() != Some(self.sequence) {
            return Err(invalid());
        }
        if kind == STATUS {
            let code = d.number().ok_or_else(invalid)?;
            d.string().ok_or_else(invalid)?; // Never surface untrusted status text.
            d.string().ok_or_else(invalid)?;
            if !d.0.is_empty() {
                return Err(invalid());
            }
            if code == 1 {
                if !matches!(req[4], READ | READDIR) {
                    return Err(invalid());
                }
                self.ready = true;
                return Ok(None);
            }
            if code != 0 {
                self.ready = !matches!(code, 5..=7);
                return Err(failure(code));
            }
        }
        if kind != expected {
            return Err(invalid());
        }
        let result = parse(&mut d).ok_or_else(invalid)?;
        if !d.0.is_empty() {
            return Err(invalid());
        }
        self.ready = true;
        Ok(Some(result))
    }

    async fn ack(&mut self, req: Vec<u8>) -> Result<()> {
        self.request(req, STATUS, |_| Some(()))
            .await?
            .ok_or_else(invalid)
    }
    async fn handle(&mut self, req: Vec<u8>) -> Result<Vec<u8>> {
        self.request(req, HANDLE, |d| {
            let h = d.string()?;
            (h.len() <= 256).then(|| h.to_vec())
        })
        .await?
        .ok_or_else(invalid)
    }
    pub(super) async fn realpath(&mut self, path: &str) -> Result<String> {
        self.request(path_packet(REALPATH, path)?, NAME, |d| {
            if d.number()? != 1 {
                return None;
            }
            let (bytes, _, _) = d.name()?;
            let path = std::str::from_utf8(bytes).ok()?;
            check_path(path).ok()?;
            let rest = path.strip_prefix('/')?;
            if !rest.is_empty() && !rest.split('/').all(filename) {
                return None;
            }
            Some(path.to_owned())
        })
        .await?
        .ok_or_else(invalid)
    }
    pub(super) async fn lstat(&mut self, path: &str) -> Result<Entry> {
        self.request(path_packet(LSTAT, path)?, ATTRS, |d| {
            let (kind, size) = d.attrs()?;
            Some(Entry {
                name: path.rsplit('/').next()?.to_owned(),
                kind,
                size,
            })
        })
        .await?
        .ok_or_else(invalid)
    }
    pub(super) async fn list(
        &mut self,
        path: &str,
        cancelled: impl Fn() -> bool,
    ) -> Result<Vec<Entry>> {
        let dir = self.handle(path_packet(OPENDIR, path)?).await?;
        let result = self.read_directory(&dir, cancelled).await;
        let closed = self.close(&dir).await;
        let entries = result?;
        closed?;
        Ok(entries)
    }
    async fn read_directory(
        &mut self,
        dir: &[u8],
        cancelled: impl Fn() -> bool,
    ) -> Result<Vec<Entry>> {
        let mut entries = Vec::new();
        let mut remaining = DIRECTORY_BYTES;
        loop {
            if cancelled() {
                return Err(Error::Cancelled);
            }
            let page = self
                .request(packet(READDIR, dir), NAME, |d| {
                    let raw = d.0.len();
                    let count = d.number()? as usize;
                    if count == 0 || count > d.0.len() / 12 {
                        return None;
                    }
                    let mut overflow = raw > remaining;
                    for _ in 0..count {
                        let (name, kind, size) = d.name()?;
                        if !overflow
                            && let Ok(name) = std::str::from_utf8(name)
                            && filename(name)
                        {
                            if entries.len() == DIRECTORY_LIMIT {
                                overflow = true;
                            } else {
                                entries.push(Entry {
                                    name: name.to_owned(),
                                    kind,
                                    size,
                                });
                            }
                        }
                    }
                    remaining = remaining.saturating_sub(raw);
                    Some(overflow)
                })
                .await?;
            match page {
                None => return Ok(entries),
                Some(true) => return Err(message("目录超过 10,000 项或 4 MiB，请直接打开子目录")),
                Some(false) => {}
            }
        }
    }
    pub(super) async fn open_read(&mut self, path: &str) -> Result<Vec<u8>> {
        let mut req = path_packet(OPEN, path)?;
        req.extend_from_slice(&1u32.to_be_bytes()); // READ
        req.extend_from_slice(&0u32.to_be_bytes());
        self.handle(req).await
    }
    pub(super) async fn create_exclusive(&mut self, path: &str) -> Result<Vec<u8>> {
        let mut req = path_packet(OPEN, path)?;
        req.extend_from_slice(&0x2au32.to_be_bytes()); // WRITE | CREAT | EXCL
        req.extend_from_slice(&4u32.to_be_bytes()); // permissions
        req.extend_from_slice(&0o600u32.to_be_bytes());
        self.handle(req).await
    }
    pub(super) async fn read(
        &mut self,
        handle: &[u8],
        offset: u64,
        len: u32,
    ) -> Result<Option<Vec<u8>>> {
        if len == 0 || len as usize > CHUNK_LIMIT {
            return Err(invalid());
        }
        let mut req = packet(READ, handle);
        req.extend_from_slice(&offset.to_be_bytes());
        req.extend_from_slice(&len.to_be_bytes());
        self.request(req, DATA, |d| {
            let data = d.string()?;
            (!data.is_empty() && data.len() <= len as usize).then(|| data.to_vec())
        })
        .await
    }
    pub(super) async fn write(&mut self, handle: &[u8], offset: u64, data: &[u8]) -> Result<()> {
        if data.len() > CHUNK_LIMIT {
            return Err(invalid());
        }
        let mut req = packet(WRITE, handle);
        req.extend_from_slice(&offset.to_be_bytes());
        string(&mut req, data);
        self.ack(req).await
    }
    pub(super) async fn close(&mut self, handle: &[u8]) -> Result<()> {
        self.ack(packet(CLOSE, handle)).await
    }
    pub(super) async fn remove(&mut self, path: &str) -> Result<()> {
        self.ack(path_packet(REMOVE, path)?).await
    }
    pub(super) async fn rename(&mut self, old: &str, new: &str) -> Result<()> {
        check_path(new)?;
        let mut req = path_packet(RENAME, old)?;
        string(&mut req, new.as_bytes());
        self.ack(req).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{DuplexStream, duplex};

    async fn reply(peer: &mut DuplexStream, kind: u8, id: u32, payload: &[u8]) {
        peer.write_u32(payload.len() as u32 + 5).await.unwrap();
        peer.write_u8(kind).await.unwrap();
        peer.write_u32(id).await.unwrap();
        peer.write_all(payload).await.unwrap();
    }
    async fn status(peer: &mut DuplexStream, id: u32, code: u32) {
        let mut p = code.to_be_bytes().to_vec();
        string(&mut p, b"untrusted\x1b[0m");
        string(&mut p, b"");
        reply(peer, STATUS, id, &p).await;
    }
    async fn request_from(peer: &mut DuplexStream, op: u8, id: u32) -> Vec<u8> {
        let n = peer.read_u32().await.unwrap() as usize;
        assert_eq!(peer.read_u8().await.unwrap(), op);
        assert_eq!(peer.read_u32().await.unwrap(), id);
        let mut p = vec![0; n - 5];
        peer.read_exact(&mut p).await.unwrap();
        p
    }
    async fn fixture() -> (Client<DuplexStream>, DuplexStream) {
        let (stream, mut peer) = duplex(4096);
        reply(&mut peer, 2, 3, b"\0\0\0\x01a\0\0\0\x01b").await;
        let client = Client::new(stream).await.unwrap();
        assert!(request_from(&mut peer, 1, 3).await.is_empty());
        (client, peer)
    }
    fn names(items: &[(&[u8], u32)]) -> Vec<u8> {
        let mut p = (items.len() as u32).to_be_bytes().to_vec();
        for (name, mode) in items {
            string(&mut p, name);
            string(&mut p, b"ignore me");
            p.extend_from_slice(&0x8000_000fu32.to_be_bytes());
            p.extend_from_slice(&123u64.to_be_bytes());
            p.extend_from_slice(&[0; 8]);
            p.extend_from_slice(&mode.to_be_bytes());
            p.extend_from_slice(&[0; 8]);
            p.extend_from_slice(&1u32.to_be_bytes());
            string(&mut p, b"attribute");
            string(&mut p, b"value");
        }
        p
    }
    #[tokio::test(flavor = "current_thread")]
    async fn lists_multiple_pages_filters_invalid_names_then_closes_directory() {
        let (mut client, mut peer) = fixture().await;
        reply(&mut peer, NAME, 1, &names(&[(b"/home", 0)])).await;
        assert_eq!(client.realpath(".").await.unwrap(), "/home");
        reply(&mut peer, HANDLE, 2, b"\0\0\0\x01d").await;
        let p = names(&[
            (b".", 0),
            (b"..", 0),
            (b"../out", 0),
            (b"/abs", 0),
            (b"\xff", 0),
            (b"line\nfeed", 0),
            ("测试 目录".as_bytes(), 0o40755),
        ]);
        reply(&mut peer, NAME, 3, &p).await;
        reply(
            &mut peer,
            NAME,
            4,
            &names(&[(b" a.fa ", 0o100644), (b"link", 0o120777)]),
        )
        .await;
        status(&mut peer, 5, 1).await;
        status(&mut peer, 6, 0).await;
        let items = client.list("/home", || false).await.unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].name, "测试 目录");
        assert!(items[0].kind == Kind::Directory);
        assert_eq!(items[1].name, " a.fa ");
        assert!(items[1].kind == Kind::File);
        assert_eq!(items[1].size, Some(123));
        assert!(items[2].kind == Kind::Link);
        for (i, op) in [REALPATH, OPENDIR, READDIR, READDIR, READDIR, CLOSE]
            .into_iter()
            .enumerate()
        {
            let req = request_from(&mut peer, op, i as u32 + 1).await;
            if i >= 2 {
                assert_eq!(req, b"\0\0\0\x01d");
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn missing_and_permission_errors_are_localized_and_creation_is_exclusive() {
        let (mut client, mut peer) = fixture().await;
        status(&mut peer, 1, 2).await;
        status(&mut peer, 2, 3).await;
        reply(&mut peer, HANDLE, 3, b"\0\0\0\x01h").await;
        status(&mut peer, 4, 0).await;
        assert!(matches!(client.lstat("/new").await, Err(Error::Missing)));
        assert!(
            matches!(client.open_read("/other").await,Err(Error::Message(e)) if !e.contains("untrusted"))
        );
        let h = client.create_exclusive("/new").await.unwrap();
        client.write(&h, 1 << 40, b"\0\xff").await.unwrap();
        request_from(&mut peer, LSTAT, 1).await;
        request_from(&mut peer, OPEN, 2).await;
        let open = request_from(&mut peer, OPEN, 3).await;
        let mut d = Decoder(&open);
        assert_eq!(d.string().unwrap(), b"/new");
        assert_eq!(d.number(), Some(0x2a));
        assert_eq!(d.number(), Some(4));
        assert_eq!(d.number(), Some(0o600));
        let write = request_from(&mut peer, WRITE, 4).await;
        let mut d = Decoder(&write);
        assert_eq!(d.string().unwrap(), b"h");
        assert_eq!(d.take(8).unwrap(), &(1u64 << 40).to_be_bytes());
        assert_eq!(d.string().unwrap(), b"\0\xff");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn short_reads_are_valid_but_mismatched_or_oversized_replies_poison_the_stream() {
        let (mut client, mut peer) = fixture().await;
        reply(&mut peer, DATA, 1, b"\0\0\0\x01x").await;
        assert_eq!(client.read(b"h", 0, 32).await.unwrap(), Some(vec![b'x']));
        status(&mut peer, 2, 1).await;
        assert_eq!(client.read(b"h", 1, 32).await.unwrap(), None);
        reply(&mut peer, DATA, 3, b"\0\0\0\x02xy").await;
        assert!(client.read(b"h", 2, 1).await.is_err());
        assert!(!client.ready);
        assert!(client.remove("/temp").await.is_err());
        let (mut client, mut peer) = fixture().await;
        status(&mut peer, 42, 0).await;
        assert!(client.close(b"h").await.is_err());
        assert!(!client.ready);
        let (mut client, mut peer) = fixture().await;
        peer.write_u32(u32::MAX).await.unwrap();
        assert!(client.open_read("/file").await.is_err());
        assert!(!client.ready);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn canonical_paths_are_absolute_safe_utf8() {
        for bad in [
            "relative",
            "//server",
            "/bad/../dir",
            "/bad/./dir",
            "/a\\b",
            "/a\n",
            "/bad\u{202e}",
        ] {
            let (mut client, mut peer) = fixture().await;
            reply(&mut peer, NAME, 1, &names(&[(bad.as_bytes(), 0)])).await;
            assert!(client.realpath(".").await.is_err());
            assert!(!client.ready);
        }
        let (mut client, mut peer) = fixture().await;
        reply(&mut peer, NAME, 1, &names(&[(b"/", 0)])).await;
        assert_eq!(client.realpath(".").await.unwrap(), "/");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn interrupted_request_cannot_be_reused_or_send_cleanup_bytes() {
        let (mut client, mut peer) = fixture().await;
        tokio::select! {
            biased;
            _ = client.lstat("/x") => panic!("peer has not replied"),
            _ = request_from(&mut peer,LSTAT,1) => {}
        }
        assert!(client.remove("/tmp").await.is_err());
        drop(client);
        assert_eq!(peer.read(&mut [0; 1]).await.unwrap(), 0);
    }
}
