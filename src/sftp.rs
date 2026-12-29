//! Each operation uses a separate subsystem on the session already authenticated
//! for this tab. Nothing here can create a socket, request a password or run a shell.
use crate::{
    files::{Entry, Job, Kind, Operation, Update},
    protocol::Event,
};
use russh::{ChannelMsg, client};
use std::{
    sync::atomic::Ordering,
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, time::timeout};
mod transfer;
mod wire;

#[derive(Debug)]
enum Error {
    Message(String),
    Exists,
    Missing,
    Cancelled,
}
type Result<T> = std::result::Result<T, Error>;
impl From<Error> for Update {
    fn from(e: Error) -> Self {
        Self::Failed(match e {
            Error::Message(m) => m,
            Error::Missing => "远端路径不存在".into(),
            Error::Exists => "目标已有同名文件，未覆盖".into(),
            Error::Cancelled => return Self::Cancelled,
        })
    }
}

async fn run<H: client::Handler>(
    session: &client::Handle<H>,
    job: Job,
    events: &mpsc::Sender<Event>,
) -> Result<Update> {
    let cancelled = || job.cancelled.load(Ordering::Relaxed) || events.is_closed();
    if cancelled() {
        return Err(Error::Cancelled);
    }
    let unavailable = || Error::Message("服务器未开启 SFTP 或拒绝新通道".into());
    let channel = timeout(Duration::from_secs(15), async {
        let mut channel = session
            .channel_open_session()
            .await
            .map_err(|_| unavailable())?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(|_| unavailable())?;
        loop {
            match channel.wait().await {
                Some(ChannelMsg::Success) => return Ok(channel),
                Some(ChannelMsg::WindowAdjusted { .. }) => continue,
                _ => {
                    let _ = channel.close().await;
                    return Err(unavailable());
                }
            }
        }
    })
    .await
    .map_err(|_| Error::Message("打开 SFTP 通道超时".into()))??;
    let mut client = wire::Client::new(channel.into_stream()).await?;
    if cancelled() {
        return Err(Error::Cancelled);
    }
    let mut last = None::<Instant>;
    let progress = |done, total| {
        if cancelled() {
            return Err(Error::Cancelled);
        }
        if last.is_none_or(|at| at.elapsed() >= Duration::from_millis(100)) {
            let _ = events.try_send(Event::Files(Update::Progress(done, total)));
            last = Some(Instant::now());
        }
        Ok(())
    };
    match job.op {
        Operation::List(path) => {
            let path = client.realpath(&path).await?;
            let mut entries = client.list(&path, cancelled).await?;
            if cancelled() {
                return Err(Error::Cancelled);
            }
            entries.sort_unstable_by(|a, b| {
                let key = |e: &Entry| (e.name.starts_with('.'), e.kind != Kind::Directory);
                key(a).cmp(&key(b)).then_with(|| a.name.cmp(&b.name))
            });
            Ok(Update::Directory { path, entries })
        }
        Operation::Upload { local, remote } => {
            transfer::upload(&mut client, &local, &remote, progress)
                .await
                .map(Update::Finished)
        }
        Operation::Download { local, remote } => {
            transfer::download(&mut client, &local, &remote, progress)
                .await
                .map(Update::Finished)
        }
    }
}

pub async fn serve<H: client::Handler>(
    session: &client::Handle<H>,
    mut requests: mpsc::Receiver<Box<Job>>,
    events: &mpsc::Sender<Event>,
) {
    while let Some(job) = requests.recv().await {
        let response = run(session, *job, events).await.unwrap_or_else(Into::into);
        if events.send(Event::Files(response)).await.is_err() {
            break;
        }
    }
}
#[cfg(test)]
mod roundtrip;
