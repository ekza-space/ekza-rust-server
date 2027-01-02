//! One replaceable aggregate per UTC hour. This worker owns the counters
//! and all disk I/O, so a slow volume never holds the rooms' async executor.
use super::{
    counts::{Counts, HISTORY},
    Message,
};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn path(root: &Path, h: u64) -> PathBuf {
    root.join(format!("hour-{h}.json"))
}

pub(super) fn load(root: &Path, now: u64) -> io::Result<Counts> {
    fs::create_dir_all(root)?;
    let mut counts = Counts::default();
    for file in fs::read_dir(root)? {
        let file = file?;
        let name = file.file_name();
        let Some(h) = name
            .to_str()
            .and_then(|n| n.strip_prefix("hour-"))
            .and_then(|n| n.strip_suffix(".json"))
            .and_then(|n| n.parse::<u64>().ok())
        else {
            continue;
        };
        if file.path() != path(root, h) {
            continue;
        }
        if now / 3600 >= h + HISTORY {
            fs::remove_file(file.path())?;
        } else {
            counts
                .hours
                .insert(h, serde_json::from_slice(&fs::read(file.path())?)?);
        }
    }
    Ok(counts)
}

fn save(counts: &mut Counts, root: &Path, now: u64) -> io::Result<()> {
    while let Some((&h, _)) = counts.hours.first_key_value() {
        if h + HISTORY > now / 3600 {
            break;
        }
        match fs::remove_file(path(root, h)) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        counts.hours.remove(&h);
        counts.dirty.remove(&h);
    }
    while let Some(&h) = counts.dirty.first() {
        let tmp = root.join("hour.tmp");
        let bytes = serde_json::to_vec(&counts.hours[&h])?;
        fs::write(&tmp, bytes)?;
        fs::rename(tmp, path(root, h))?;
        counts.dirty.remove(&h);
    }
    Ok(())
}

pub(super) fn run(
    root: PathBuf,
    rx: Receiver<Message>,
    ready: std::sync::mpsc::Sender<io::Result<()>>,
) {
    let mut counts = match load(&root, now()) {
        Ok(c) => c,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let _ = ready.send(Ok(()));
    let started = Instant::now();
    let mut flushed = started;
    let mut saved = true;
    let mut sampled_hour = None;
    loop {
        let msg = rx.recv_timeout(Duration::from_secs(1));
        let ts = now();
        counts.tick(ts);
        if sampled_hour != Some(ts / 3600) {
            sampled_hour = Some(ts / 3600);
            counts.product(ts / 3600);
            counts.metric(
                super::Metric::Activity(super::activity::Event::Coverage),
                ts,
            );
        }
        match msg {
            Ok(Message::Landing(event, reply)) => {
                let _ = reply.send(counts.landing(event, ts));
            }
            Ok(Message::Metric(metric)) => counts.metric(metric, ts),
            Ok(Message::Visit(visit, reply)) => {
                let _ = reply.send(counts.visit(visit, ts));
            }
            Ok(Message::Report(hours, reply)) => {
                let _ = reply.send(counts.report(ts, hours, started.elapsed().as_secs(), saved));
            }
            Err(RecvTimeoutError::Timeout) => (),
            Ok(Message::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                if let Err(e) = save(&mut counts, &root, ts) {
                    tracing::error!(%e,"pulse final save failed");
                }
                break;
            }
        }
        if flushed.elapsed() >= Duration::from_secs(10) {
            saved = save(&mut counts, &root, ts)
                .map_err(|e| tracing::error!(%e,"pulse save failed"))
                .is_ok();
            flushed = Instant::now();
        }
    }
}
