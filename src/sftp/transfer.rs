//! One bounded chunk at a time. Only publish a completed file, and never
//! replace a destination that appeared while the transfer was in progress.
use super::{Error, Kind, Result, wire::Client};
use ring::rand::{SecureRandom, SystemRandom};
use rustix::fs::{Mode, OFlags};
use std::{fs::Metadata, io::ErrorKind, path::Path};
use tempfile::TempPath;
use tokio::{
    fs::File,
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    task::spawn_blocking,
};

const CHUNK: usize = 32 * 1024;

fn message(text: &str) -> Error {
    Error::Message(text.to_owned())
}

fn next_offset(offset: u64, bytes: usize, total: Option<u64>) -> Result<u64> {
    offset
        .checked_add(bytes as u64)
        .filter(|&n| n > offset && bytes <= CHUNK && total.is_none_or(|limit| n <= limit))
        .ok_or_else(|| message("文件长度异常，已停止传输"))
}

fn complete(offset: u64, total: Option<u64>) -> Result<u64> {
    if total.is_some_and(|size| size != offset) {
        return Err(message("文件大小已变化，未保存不完整的文件"));
    }
    Ok(offset)
}

fn remote_temp(destination: &str) -> Result<String> {
    let (directory, _) = destination
        .rsplit_once('/')
        .filter(|(_, name)| !matches!(*name, "" | "." | ".."))
        .ok_or_else(|| message("远端文件名无效"))?;
    if !destination.starts_with('/')
        || destination.chars().any(char::is_control)
        || directory.split('/').any(|part| part == "..")
    {
        return Err(message("远端目标路径无效"));
    }
    let mut bytes = [0; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| message("未能生成远端临时文件名"))?;
    let id = u128::from_be_bytes(bytes);
    // Do not append a suffix to an already long destination name.
    Ok(format!("{directory}/.tidetty-{id:032x}.part"))
}

async fn require_missing<S: AsyncRead + AsyncWrite + Unpin>(
    client: &mut Client<S>,
    remote: &str,
) -> Result<()> {
    match client.lstat(remote).await {
        Err(Error::Missing) => Ok(()),
        Ok(_) => Err(Error::Exists),
        Err(err) => Err(err),
    }
}

async fn source(path: &Path) -> Result<(File, Metadata)> {
    let path = path.to_owned();
    spawn_blocking(move || {
        let fd = rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(|_| message("无法打开本机文件，请检查权限或选择原始文件"))?;
        let file = std::fs::File::from(fd);
        let info = file
            .metadata()
            .map_err(|_| message("无法读取本机文件信息"))?;
        if !info.is_file() {
            return Err(message("只能上传普通文件"));
        }
        Ok((File::from_std(file), info))
    })
    .await
    .map_err(|_| message("读取本机文件的任务已中断"))?
}

pub(super) async fn upload<S: AsyncRead + AsyncWrite + Unpin>(
    client: &mut Client<S>,
    local: &Path,
    remote: &str,
    mut progress: impl FnMut(u64, Option<u64>) -> Result<()>,
) -> Result<u64> {
    let temporary = remote_temp(remote)?;
    let (mut input, initial) = source(local).await?;
    let total = Some(initial.len());
    progress(0, total)?;
    require_missing(client, remote).await?;
    let handle = client.create_exclusive(&temporary).await?;
    let written = async {
        let mut offset = 0;
        let mut chunk = vec![0; CHUNK];
        loop {
            let n = input
                .read(&mut chunk)
                .await
                .map_err(|_| message("读取本机文件失败"))?;
            if n == 0 {
                break;
            }
            let next = next_offset(offset, n, total)?;
            client.write(&handle, offset, &chunk[..n]).await?;
            offset = next;
            progress(offset, total)?;
        }
        let end = input
            .metadata()
            .await
            .map_err(|_| message("无法复核本机文件信息"))?;
        if initial.len() != end.len() || initial.modified().ok() != end.modified().ok() {
            return Err(message("上传期间本机文件已修改，请重试"));
        }
        complete(offset, total)
    }
    .await;
    // Even cancellation or a local read error must release the remote handle.
    let closed = client.close(&handle).await;
    let result = async {
        let count = written?;
        closed?;
        require_missing(client, remote).await?;
        progress(count, total)?;
        // Standard SFTP v3 rename, never an overwriting POSIX extension.
        client.rename(&temporary, remote).await?;
        Ok(count)
    }
    .await;
    if result.is_err() && client.remove(&temporary).await.is_err() {
        return Err(message(
            "上传未能确认，远端目录可能留有 .tidetty-*.part 临时文件",
        ));
    }
    result
}

async fn stage(path: &Path) -> Result<(File, TempPath)> {
    let path = path.to_owned();
    spawn_blocking(move || {
        let parent = path
            .parent()
            .filter(|_| path.is_absolute() && path.file_name().is_some())
            .ok_or_else(|| message("请选择有效的本机文件路径"))?;
        match path.symlink_metadata() {
            Ok(_) => return Err(Error::Exists),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(_) => return Err(message("无法检查本机目标文件")),
        }
        let (file, guard) = tempfile::Builder::new()
            .prefix(".tidetty-")
            .suffix(".part")
            .tempfile_in(parent)
            .map_err(|_| message("无法在本机目标目录创建临时文件"))?
            .into_parts();
        Ok((File::from_std(file), guard))
    })
    .await
    .map_err(|_| message("创建本机临时文件的任务已中断"))?
}

async fn publish(temporary: TempPath, target: &Path) -> Result<()> {
    let target = target.to_owned();
    spawn_blocking(move || {
        temporary.persist_noclobber(target).map_err(|err| {
            if err.error.kind() == ErrorKind::AlreadyExists {
                Error::Exists
            } else {
                message("本机文件保存失败")
            }
        })
    })
    .await
    .map_err(|_| message("保存本机文件的任务已中断"))?
}

pub(super) async fn download<S: AsyncRead + AsyncWrite + Unpin>(
    client: &mut Client<S>,
    local: &Path,
    remote: &str,
    mut progress: impl FnMut(u64, Option<u64>) -> Result<()>,
) -> Result<u64> {
    let info = client.lstat(remote).await?;
    if info.kind != Kind::File {
        return Err(message("只能下载普通文件"));
    }
    let total = info.size;
    progress(0, total)?;
    let (mut output, temporary) = stage(local).await?;
    let handle = client.open_read(remote).await?;
    let copied = async {
        let mut offset = 0;
        while let Some(data) = client.read(&handle, offset, CHUNK as u32).await? {
            let next = next_offset(offset, data.len(), total)?;
            output
                .write_all(&data)
                .await
                .map_err(|_| message("写入本机文件失败，请检查可用空间"))?;
            offset = next;
            progress(offset, total)?;
        }
        complete(offset, total)
    }
    .await;
    let closed = client.close(&handle).await;
    let count = copied?;
    closed?;
    output
        .flush()
        .await
        .map_err(|_| message("写入本机文件失败"))?;
    output
        .sync_all()
        .await
        .map_err(|_| message("同步本机文件失败"))?;
    drop(output);
    progress(count, total)?;
    publish(temporary, local).await?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_staging_is_unique_and_stays_in_the_selected_directory() {
        for prefix in ["/", "/项目 目录/"] {
            let destination = format!("{prefix}sample.txt");
            let Ok(a) = remote_temp(&destination) else {
                panic!()
            };
            let Ok(b) = remote_temp(&destination) else {
                panic!()
            };
            assert_ne!(a, b);
            assert!(a.starts_with(&format!("{prefix}.tidetty-")) && a.ends_with(".part"));
            assert_eq!(Path::new(&a).parent(), Path::new(&destination).parent());
        }
        for invalid in ["name", "/tmp/", "/tmp/..", "/tmp/../file", "/x\ny"] {
            assert!(remote_temp(invalid).is_err());
        }
    }

    #[test]
    fn handles_short_reads_empty_files_and_changed_lengths() {
        assert!(matches!(complete(0, Some(0)), Ok(0)));
        assert!(matches!(next_offset(4, 9, Some(16)), Ok(13)));
        assert!(matches!(complete(13, None), Ok(13)));
        assert!(complete(13, Some(16)).is_err());
        assert!(next_offset(13, 0, None).is_err());
        assert!(next_offset(13, 4, Some(16)).is_err());
        assert!(next_offset(u64::MAX, 1, None).is_err());
        assert!(next_offset(0, CHUNK + 1, None).is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn local_staging_cleans_up_and_never_replaces_a_racing_file() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("文件 A.txt");
        let Ok((file, temp)) = stage(&dest).await else {
            panic!()
        };
        drop(file);
        drop(temp);
        assert_eq!(dir.path().read_dir().unwrap().count(), 0);
        let Ok((file, temp)) = stage(&dest).await else {
            panic!()
        };
        drop(file);
        std::fs::write(&dest, b"other").unwrap();
        assert!(matches!(publish(temp, &dest).await, Err(Error::Exists)));
        assert_eq!(std::fs::read(&dest).unwrap(), b"other");
        assert_eq!(dir.path().read_dir().unwrap().count(), 1);
        assert!(matches!(stage(&dest).await, Err(Error::Exists)));
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&dest, &link).unwrap();
        assert!(source(&link).await.is_err());
        assert!(source(dir.path()).await.is_err());
        assert!(source(&dest).await.is_ok());
    }
}
