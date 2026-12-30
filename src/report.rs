//! Le rapport du service, au format texte de Prometheus, et la relecture régulière des objets.

use std::collections::BTreeMap;
use std::fmt::{Display, Write};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::journal;
use crate::store::Store;

/// Bornes des durées, en secondes.
const BOUNDS: [f64; 10] = [0.001, 0.005, 0.01, 0.05, 0.1, 0.5, 1.0, 5.0, 10.0, 30.0];
/// Débit moyen de la relecture, en octets par seconde : elle ne doit pas gêner les clients.
const CHECK_RATE: f64 = 20e6;

#[derive(Default)]
struct Durations {
    /// Par borne, puis au-delà de la dernière.
    slots: [u64; BOUNDS.len() + 1],
    sum: f64,
}

/// Résultat de la dernière relecture terminée.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Checked {
    pub good: u64,
    pub damaged: u64,
    pub bytes: u64,
    pub seconds: f64,
    /// Secondes depuis 1970.
    pub ended: u64,
}

#[derive(Default)]
struct State {
    requests: BTreeMap<(&'static str, u16), u64>,
    durations: BTreeMap<&'static str, Durations>,
    checked: Option<Checked>,
}

pub struct Report {
    started: u64,
    state: Mutex<State>,
}

/// Ce que le service sait au moment où le rapport est demandé.
pub struct Now {
    pub connections: usize,
    pub transfers: usize,
    /// Octets libres pour le service, et taille du disque.
    pub disk: Option<(u64, u64)>,
}

fn epoch() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl Default for Report {
    fn default() -> Self {
        Self { started: epoch(), state: Mutex::default() }
    }
}

impl Report {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Une requête terminée. La méthode vient du client : hors des quatre connues, elle est « autre », sans
    /// quoi n'importe qui ferait grossir le rapport sans fin.
    pub fn request(&self, method: &str, status: u16, took: Duration) {
        let method = ["GET", "HEAD", "PUT", "DELETE"].into_iter().find(|m| *m == method).unwrap_or("autre");
        let seconds = took.as_secs_f64();
        let mut state = self.state();
        *state.requests.entry((method, status)).or_default() += 1;
        let durations = state.durations.entry(method).or_default();
        durations.slots[BOUNDS.iter().position(|b| seconds <= *b).unwrap_or(BOUNDS.len())] += 1;
        durations.sum += seconds;
    }

    /// Relit tous les objets, sans hâte. Un objet abîmé va au journal et au rapport.
    pub fn check(&self, store: &Store) {
        let start = Instant::now();
        let mut seen = Checked { good: 0, damaged: 0, bytes: 0, seconds: 0.0, ended: 0 };
        let walked = store.each(|path, object| match object {
            Ok(object) => {
                (seen.good, seen.bytes) = (seen.good + 1, seen.bytes + object.card.size);
                std::thread::sleep(Duration::from_secs_f64(object.card.size as f64 / CHECK_RATE));
            }
            Err(e) => {
                seen.damaged += 1;
                journal::error(format!("relecture : {} : {e}", path.display()));
            }
        });
        if let Err(e) = walked {
            return journal::error(format!("relecture interrompue : {e}"));
        }
        (seen.seconds, seen.ended) = (start.elapsed().as_secs_f64(), epoch());
        journal::line(format!("relecture : {} objets intacts, {} en défaut", seen.good, seen.damaged));
        self.state().checked = Some(seen);
    }

    pub fn text(&self, now: &Now) -> String {
        let mut out = String::with_capacity(4096);
        let mut one = |name: &str, kind: &str, help: &str, value: &dyn Display| {
            let _ = writeln!(out, "# HELP sompitra_{name} {help}\n# TYPE sompitra_{name} {kind}\nsompitra_{name} {value}");
        };
        one("start_time_seconds", "gauge", "Démarrage du service, en secondes depuis 1970.", &self.started);
        one("connections", "gauge", "Connexions ouvertes.", &now.connections);
        one("transfers", "gauge", "Dépôts et lectures en cours.", &now.transfers);
        if let Some((free, size)) = now.disk {
            one("disk_free_bytes", "gauge", "Place libre sur le disque des objets.", &free);
            one("disk_size_bytes", "gauge", "Taille du disque des objets.", &size);
        }
        let state = self.state();
        if let Some(c) = state.checked {
            one("check_end_time_seconds", "gauge", "Fin de la dernière relecture complète, en secondes depuis 1970.", &c.ended);
            one("check_duration_seconds", "gauge", "Durée de la dernière relecture complète.", &c.seconds);
            one("objects", "gauge", "Objets intacts à la dernière relecture.", &c.good);
            one("objects_bytes", "gauge", "Taille de ces objets.", &c.bytes);
            one("objects_damaged", "gauge", "Objets en défaut à la dernière relecture.", &c.damaged);
        }
        let _ = writeln!(
            out,
            "# HELP sompitra_info Version du programme.\n# TYPE sompitra_info gauge\nsompitra_info{{version=\"{}\"}} 1",
            env!("CARGO_PKG_VERSION")
        );
        out.push_str(
            "# HELP sompitra_requests_total Requêtes, hors contrôle de santé.\n# TYPE sompitra_requests_total counter\n",
        );
        for ((method, status), count) in &state.requests {
            let _ = writeln!(out, "sompitra_requests_total{{method=\"{method}\",status=\"{status}\"}} {count}");
        }
        out.push_str(
            "# HELP sompitra_request_duration_seconds Durée jusqu'au début de la réponse.\n# TYPE sompitra_request_duration_seconds histogram\n",
        );
        for (method, d) in &state.durations {
            let mut total = 0;
            for (i, slot) in d.slots.iter().enumerate() {
                total += slot;
                let bound = BOUNDS.get(i).map_or("+Inf".to_owned(), f64::to_string);
                let _ = writeln!(out, "sompitra_request_duration_seconds_bucket{{method=\"{method}\",le=\"{bound}\"}} {total}");
            }
            let _ = writeln!(out, "sompitra_request_duration_seconds_sum{{method=\"{method}\"}} {}", d.sum);
            let _ = writeln!(out, "sompitra_request_duration_seconds_count{{method=\"{method}\"}} {total}");
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    const NOW: Now = Now { connections: 3, transfers: 1, disk: Some((10, 20)) };

    #[test]
    fn compte_les_requetes_sans_grossir_au_gre_du_client() {
        let r = Report::default();
        r.request("GET", 200, Duration::from_millis(3));
        r.request("GET", 200, Duration::from_secs(60));
        for m in ["BREW", "INVENTE\"}"] {
            r.request(m, 405, Duration::ZERO);
        }
        let text = r.text(&NOW);
        for line in [
            "sompitra_requests_total{method=\"GET\",status=\"200\"} 2",
            "sompitra_requests_total{method=\"autre\",status=\"405\"} 2",
            "sompitra_request_duration_seconds_bucket{method=\"GET\",le=\"0.001\"} 0",
            "sompitra_request_duration_seconds_bucket{method=\"GET\",le=\"0.005\"} 1",
            "sompitra_request_duration_seconds_bucket{method=\"GET\",le=\"30\"} 1",
            "sompitra_request_duration_seconds_bucket{method=\"GET\",le=\"+Inf\"} 2",
            "sompitra_request_duration_seconds_count{method=\"GET\"} 2",
            "sompitra_disk_free_bytes 10",
        ] {
            assert!(text.lines().any(|l| l == line), "{line}\n{text}");
        }
        assert!(!text.contains("INVENTE") && !text.contains("sompitra_objects"));
    }

    #[test]
    fn la_relecture_voit_un_objet_abime() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        for key in ["a", "b"] {
            let mut w = store.writer(key, "").unwrap();
            w.write(b"contenu").unwrap();
            w.commit(&Sha256::digest(b"contenu").into()).unwrap();
        }
        let r = Report::default();
        let result = || r.state().checked.map(|c| (c.good, c.damaged, c.bytes));
        r.check(&store);
        assert_eq!(result(), Some((2, 0, 14)));
        let mut first = None;
        store.each(|path, _| first = Some(path.to_owned())).unwrap();
        std::fs::write(first.unwrap(), b"abime").unwrap();
        r.check(&store);
        assert_eq!(result(), Some((1, 1, 7)));
        assert!(r.text(&NOW).contains("\nsompitra_objects_damaged 1\n"));
    }
}
