//! Journal du service, écrit par un fil à part : une sortie bloquée, pleine ou fermée ne retient aucune
//! requête. La file est bornée ; au-delà, des lignes sont perdues, et leur nombre est dit.

use std::io::{BufWriter, Write, stderr, stdout};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::time::Duration;

const QUEUE: usize = 1024;

enum Entry {
    Line(String),
    Error(String),
    Flush(Sender<()>),
}

static LOST: AtomicU64 = AtomicU64::new(0);
static JOURNAL: LazyLock<SyncSender<Entry>> = LazyLock::new(|| {
    let (tx, rx) = sync_channel(QUEUE);
    std::thread::spawn(move || write(&rx));
    tx
});

/// Une erreur d'écriture est ignorée : il n'y a plus d'endroit où la dire.
fn write(entries: &Receiver<Entry>) {
    let mut out = BufWriter::new(stdout());
    while let Ok(first) = entries.recv() {
        let mut next = Some(first);
        while let Some(entry) = next {
            let _ = match entry {
                Entry::Line(line) => writeln!(out, "{line}"),
                Entry::Error(line) => writeln!(stderr(), "erreur : {line}"),
                Entry::Flush(done) => {
                    let flushed = out.flush();
                    let _ = done.send(());
                    flushed
                }
            };
            next = entries.try_recv().ok();
        }
        let lost = LOST.swap(0, Ordering::Relaxed);
        if lost > 0 {
            let _ = writeln!(out, "{lost} lignes perdues : le journal ne s'écrivait plus assez vite");
        }
        let _ = out.flush();
    }
}

fn push(entry: Entry) {
    if JOURNAL.try_send(entry).is_err() {
        LOST.fetch_add(1, Ordering::Relaxed);
    }
}

pub fn line(line: String) {
    push(Entry::Line(line));
}

pub fn error(line: String) {
    push(Entry::Error(line));
}

/// Attend que les lignes en file soient écrites, une seconde au plus.
pub fn flush() {
    let (done, written) = channel();
    push(Entry::Flush(done));
    let _ = written.recv_timeout(Duration::from_secs(1));
}
