//! Tiny SFTP v3 peer over a fragmented byte stream. Exercise the production
//! wire codec and disk staging together without touching an SSH account.
use super::{
    Error,
    transfer::{download, upload},
    wire::Client,
};
use std::collections::HashMap;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

fn number(data: &mut &[u8]) -> u32 {
    u32::from_be_bytes(data.split_off(..4).unwrap().try_into().unwrap())
}

fn string<'a>(data: &mut &'a [u8]) -> &'a [u8] {
    let len = number(data) as usize;
    data.split_off(..len).unwrap()
}

fn push_string(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend((bytes.len() as u32).to_be_bytes());
    out.extend(bytes);
}

fn status(out: &mut Vec<u8>, code: u32) {
    out[0] = 101;
    out.extend(code.to_be_bytes());
    out.extend([0; 8]); // two empty strings
}

async fn peer(mut io: DuplexStream) -> HashMap<String, Vec<u8>> {
    let mut files: HashMap<String, Vec<u8>> = HashMap::new();
    let mut open = None;
    assert_eq!(io.read_u32().await.unwrap(), 5);
    assert_eq!(io.read_u8().await.unwrap(), 1);
    assert_eq!(io.read_u32().await.unwrap(), 3);
    io.write_all(&[0, 0, 0, 5, 2, 0, 0, 0, 3]).await.unwrap();
    while let Ok(len) = io.read_u32().await {
        assert!(len <= 65536);
        let mut buf = vec![0; len as usize];
        io.read_exact(&mut buf).await.unwrap();
        let mut data = &buf[5..];
        let mut reply = vec![101];
        reply.extend_from_slice(&buf[1..5]); // request ID
        let path = std::str::from_utf8(string(&mut data)).unwrap();
        match buf[0] {
            7 => {
                // LSTAT
                if let Some(file) = files.get(path) {
                    reply[0] = 105;
                    reply.extend(5u32.to_be_bytes()); // size + permissions
                    reply.extend((file.len() as u64).to_be_bytes());
                    reply.extend(0o100600u32.to_be_bytes());
                } else {
                    status(&mut reply, 2);
                }
            }
            3 => {
                // OPEN: the path is our opaque handle
                assert!(open.replace(path.to_owned()).is_none());
                match number(&mut data) {
                    1 => {
                        assert_eq!(number(&mut data), 0);
                        assert!(files.contains_key(path));
                    }
                    0x2a => {
                        assert!(path.starts_with("/数据/.tidetty-") && path.ends_with(".part"));
                        assert_eq!(number(&mut data), 4);
                        assert_eq!(number(&mut data), 0o600);
                        assert!(files.insert(path.to_owned(), Vec::new()).is_none());
                    }
                    flags => panic!("unexpected open flags {flags}"),
                }
                reply[0] = 102;
                push_string(&mut reply, path.as_bytes());
            }
            5 | 6 => {
                // READ or WRITE
                assert_eq!(open.as_deref(), Some(path));
                let file = files.get_mut(path).unwrap();
                let offset =
                    u64::from_be_bytes(data.split_off(..8).unwrap().try_into().unwrap()) as usize;
                if buf[0] == 6 {
                    assert_eq!(offset, file.len());
                    file.extend_from_slice(string(&mut data));
                    status(&mut reply, 0);
                } else {
                    // Return short reads to force correct byte offsets.
                    let limit = number(&mut data).min(10_007) as usize;
                    if offset == file.len() {
                        status(&mut reply, 1);
                    } else {
                        reply[0] = 103;
                        push_string(&mut reply, &file[offset..file.len().min(offset + limit)]);
                    }
                }
            }
            4 => {
                // CLOSE
                assert_eq!(open.take().as_deref(), Some(path));
                status(&mut reply, 0);
            }
            13 | 18 => {
                // REMOVE or RENAME
                assert!(open.is_none());
                assert!(path.ends_with(".part"));
                let file = files.remove(path).unwrap();
                if buf[0] == 18 {
                    let destination = std::str::from_utf8(string(&mut data)).unwrap();
                    assert!(files.insert(destination.to_owned(), file).is_none());
                }
                status(&mut reply, 0);
            }
            op => panic!("unexpected packet {op}"),
        }
        assert!(data.is_empty());
        io.write_u32(reply.len() as u32).await.unwrap();
        io.write_all(&reply).await.unwrap();
    }
    assert!(open.is_none());
    files
}

#[tokio::test(flavor = "current_thread")]
async fn multipart_roundtrip_preserves_bytes_and_cleans_up_after_cancel_and_conflict() {
    let (stream, server) = tokio::io::duplex(509);
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("local.bin");
    let dest = dir.path().join("download.bin");
    let remote = "/数据/对照 1.bin";
    let input: Vec<u8> = (0..100_019).map(|i| (i % 251) as u8).collect();
    let size = input.len() as u64;
    std::fs::write(&source, &input).unwrap();
    let test = async {
        let Ok(mut client) = Client::new(stream).await else {
            panic!("SFTP handshake failed")
        };
        let cancel = |done, _| {
            if done > 0 {
                Err(Error::Cancelled)
            } else {
                Ok(())
            }
        };
        assert!(matches!(
            upload(&mut client, &source, remote, cancel).await,
            Err(Error::Cancelled)
        ));
        let mut sent = vec![];
        assert!(matches!(upload(&mut client,&source,remote,|n,total| {
            assert_eq!(total,Some(size));
            sent.push(n);
            Ok(())
        }).await,Ok(n) if n==size));
        assert!(sent.len() >= 4 && sent.windows(2).all(|v| v[0] <= v[1]));
        assert!(matches!(
            upload(&mut client, &source, remote, |_, _| Ok(())).await,
            Err(Error::Exists)
        ));
        assert!(matches!(
            download(&mut client, &dest, remote, cancel).await,
            Err(Error::Cancelled)
        ));
        assert_eq!(dir.path().read_dir().unwrap().count(), 1);
        assert!(matches!(download(&mut client,&dest,remote,|_,_| Ok(())).await,Ok(n) if n==size));
        assert_eq!(std::fs::read(&dest).unwrap(), input);
        std::fs::write(&dest, b"preserve me").unwrap();
        assert!(matches!(
            download(&mut client, &dest, remote, |_, _| Ok(())).await,
            Err(Error::Exists)
        ));
        assert_eq!(std::fs::read(&dest).unwrap(), b"preserve me");
        assert_eq!(dir.path().read_dir().unwrap().count(), 2);
    };
    let (files, ()) = tokio::join!(peer(server), test);
    assert_eq!(files.len(), 1);
    assert_eq!(files[remote], input);
}
