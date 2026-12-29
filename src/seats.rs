//! Les places des connexions. Quand toutes sont prises, une nouvelle connexion chasse la plus ancienne qui
//! ne sert à rien, d'abord parmi celles qui n'ont jamais présenté de signature valable. Des connexions
//! muettes ne peuvent donc pas fermer la porte aux vrais clients.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::Notify;

#[derive(Default)]
struct State {
    /// Une signature valable a été reçue.
    known: bool,
    /// Une requête signée est en cours, réponse comprise.
    busy: bool,
    /// Des octets attendent que le client lise.
    stalled: bool,
    /// Déjà choisie pour partir.
    leaving: bool,
    /// Ordre de la dernière activité.
    last: u64,
}

impl State {
    fn can_leave(&self) -> bool {
        !self.leaving && !(self.known && (self.busy || self.stalled))
    }
}

#[derive(Default)]
struct Room {
    seats: HashMap<u64, (State, Arc<Notify>)>,
    clock: u64,
}

#[derive(Clone, Default)]
pub struct Seats(Arc<Mutex<Room>>);

impl Seats {
    fn room(&self) -> MutexGuard<'_, Room> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn take(&self) -> Arc<Seat> {
        let mut room = self.room();
        room.clock += 1;
        let (id, leave) = (room.clock, Arc::new(Notify::new()));
        room.seats.insert(id, (State { last: id, ..State::default() }, leave.clone()));
        Arc::new(Seat { seats: self.clone(), id, leave })
    }

    /// Demande à une connexion de partir. Faux si toutes travaillent pour un client connu.
    pub fn free_one(&self) -> bool {
        let mut room = self.room();
        let chosen = room.seats.values_mut().filter(|(s, _)| s.can_leave()).min_by_key(|(s, _)| (s.known, s.last));
        let Some((state, leave)) = chosen else { return false };
        state.leaving = true;
        leave.notify_one();
        true
    }
}

/// La place d'une connexion, rendue quand elle se ferme.
pub struct Seat {
    seats: Seats,
    id: u64,
    leave: Arc<Notify>,
}

impl Seat {
    fn change(&self, f: impl FnOnce(&mut State)) {
        let mut room = self.seats.room();
        room.clock += 1;
        let now = room.clock;
        if let Some((state, _)) = room.seats.get_mut(&self.id) {
            state.last = now;
            f(state);
        }
    }

    /// Se termine quand la place est demandée.
    pub async fn asked_to_leave(&self) {
        self.leave.notified().await;
    }

    /// À appeler une fois la signature contrôlée : la connexion travaille tant que la valeur rendue existe.
    pub fn work(self: &Arc<Self>) -> Work {
        self.change(|s| (s.known, s.busy) = (true, true));
        Work(self.clone())
    }

    pub fn stalled(&self, stalled: bool) {
        self.change(|s| s.stalled = stalled);
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        self.seats.room().seats.remove(&self.id);
    }
}

pub struct Work(Arc<Seat>);

impl Drop for Work {
    fn drop(&mut self) {
        self.0.change(|s| s.busy = false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Les places libérées, dans l'ordre.
    fn leaving(seats: &Seats, all: &[&Arc<Seat>]) -> Vec<usize> {
        let gone = |i: &usize| seats.room().seats[&all[*i].id].0.leaving;
        let mut order = Vec::new();
        while seats.free_one() {
            let new: Vec<usize> = (0..all.len()).filter(|i| !order.contains(i) && gone(i)).collect();
            order.extend(new);
        }
        order
    }

    #[test]
    fn les_inconnues_partent_d_abord_puis_les_plus_anciennes() {
        let seats = Seats::default();
        let [a, b, c, d, e] = std::array::from_fn(|_| seats.take());
        drop(b.work());
        drop(a.work());
        let _transfer = c.work();
        // d et e n'ont jamais signé ; e ne lit pas ses réponses, ce qui ne la protège pas.
        e.stalled(true);
        assert_eq!(leaving(&seats, &[&a, &b, &c, &d, &e]), [3, 4, 1, 0]);
    }

    #[test]
    fn un_client_connu_qui_recoit_encore_reste() {
        let seats = Seats::default();
        let a = seats.take();
        drop(a.work());
        a.stalled(true);
        assert!(!seats.free_one());
        a.stalled(false);
        assert!(seats.free_one());
        drop(a);
        assert!(seats.room().seats.is_empty());
    }
}
