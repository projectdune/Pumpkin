use std::sync::atomic::{AtomicU32, Ordering};

/// Chunks up to this far from a player don't count: what they stand on and see next to them
/// comes first, however busy the server is.
const NEAR: i64 = 4;
/// Far above what a server gets to in a tick, so no limit.
const MOST: u32 = 100_000;
const FEWEST: u32 = 20;

/// How many distant chunks a server sends in a tick, all players together.
///
/// Building and queueing chunks is most of the work when many players arrive at once, and each
/// client asks for as many as it can take. While ticks run long the server sends fewer, in equal
/// parts for the players who wait for some, and the edge of their view fills in later; when ticks
/// are short again there is no limit.
pub struct ChunkBudget {
    limit: AtomicU32,
    /// The part of one player in this tick.
    share: AtomicU32,
    /// Players that wait for chunks, and the distant chunks they got, so far in this tick.
    waiting: AtomicU32,
    sent: AtomicU32,
}

impl Default for ChunkBudget {
    fn default() -> Self {
        Self {
            limit: AtomicU32::new(MOST),
            share: AtomicU32::new(MOST),
            waiting: AtomicU32::new(0),
            sent: AtomicU32::new(0),
        }
    }
}

impl ChunkBudget {
    /// What a player who waits for chunks can get in this tick, up to `most` chunks.
    #[must_use]
    pub fn portion(&self, most: usize) -> Portion {
        self.waiting.fetch_add(1, Ordering::Relaxed);
        Portion {
            left: most,
            distant: self.share.load(Ordering::Relaxed),
            taken: 0,
        }
    }

    /// Counts what a player got.
    pub fn spend(&self, portion: &Portion) {
        self.sent.fetch_add(portion.taken, Ordering::Relaxed);
    }

    /// Sets the limit of the next tick by how long this one took of its `interval`.
    pub fn end_tick(&self, took_nanos: i64, interval_nanos: i64) {
        let waiting = self.waiting.swap(0, Ordering::Relaxed);
        let sent = self.sent.swap(0, Ordering::Relaxed);
        let limit = self.limit.load(Ordering::Relaxed);
        let limit = if took_nanos > interval_nanos / 10 * 7 && sent > 0 {
            // From what was sent: the limit can be far above it.
            (limit.min(sent) / 4 * 3).max(FEWEST)
        } else if took_nanos < interval_nanos / 2 {
            (limit + limit / 8).min(MOST)
        } else {
            limit
        };
        self.limit.store(limit, Ordering::Relaxed);
        // Never nothing, so that nobody waits forever.
        let share = (limit / waiting.max(1)).max(1);
        self.share.store(share, Ordering::Relaxed);
    }
}

/// See [`ChunkBudget::portion`].
pub struct Portion {
    left: usize,
    distant: u32,
    taken: u32,
}

impl Portion {
    /// Takes one chunk, `dx` and `dz` chunks from the player. False when there is no room for it,
    /// and so for none that is farther away.
    pub fn take(&mut self, dx: i32, dz: i32) -> bool {
        if self.left == 0 {
            return false;
        }
        let (dx, dz) = (i64::from(dx), i64::from(dz));
        if dx * dx + dz * dz > NEAR * NEAR {
            if self.taken == self.distant {
                return false;
            }
            self.taken += 1;
        }
        self.left -= 1;
        true
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.left == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TICK: i64 = 50_000_000;

    /// A tick in which `players` each want `wanted` distant chunks. Returns how many each got.
    fn tick(budget: &ChunkBudget, players: usize, wanted: usize, took: i64) -> Vec<usize> {
        let got = (0..players)
            .map(|_| {
                let mut portion = budget.portion(wanted);
                let got = (0..wanted).take_while(|_| portion.take(20, 0)).count();
                budget.spend(&portion);
                got
            })
            .collect();
        budget.end_tick(took, TICK);
        got
    }

    #[test]
    fn short_ticks_have_no_limit() {
        let budget = ChunkBudget::default();
        for _ in 0..50 {
            assert_eq!(tick(&budget, 90, 64, TICK / 5), [64; 90]);
        }
    }

    #[test]
    fn long_ticks_send_less_at_once_and_in_equal_parts() {
        let budget = ChunkBudget::default();
        tick(&budget, 90, 64, TICK * 2);
        let got = tick(&budget, 90, 64, TICK * 2);
        assert_eq!(got, [48; 90]);
        for _ in 0..30 {
            tick(&budget, 90, 64, TICK * 2);
        }
        // Everybody still gets some.
        assert_eq!(tick(&budget, 90, 64, TICK * 2), [1; 90]);
    }

    #[test]
    fn the_limit_ends_when_ticks_are_short_again() {
        let budget = ChunkBudget::default();
        for _ in 0..30 {
            tick(&budget, 90, 64, TICK * 2);
        }
        // Neither long nor short: it stays.
        tick(&budget, 10, 64, TICK * 6 / 10);
        let before = tick(&budget, 10, 64, TICK * 6 / 10);
        assert_eq!(tick(&budget, 10, 64, TICK * 6 / 10), before);
        let ticks = (0..200)
            .position(|_| tick(&budget, 90, 64, TICK / 5) == [64; 90])
            .unwrap();
        assert!((10..80).contains(&ticks), "{ticks} ticks");
    }

    #[test]
    fn a_long_tick_without_chunks_changes_nothing() {
        let budget = ChunkBudget::default();
        tick(&budget, 0, 0, TICK * 40);
        assert_eq!(tick(&budget, 1, 500, TICK / 5), [500]);
    }

    #[test]
    fn near_chunks_do_not_count() {
        let budget = ChunkBudget::default();
        for _ in 0..30 {
            tick(&budget, 90, 64, TICK * 2);
        }
        let mut portion = budget.portion(64);
        assert!((0..30).all(|_| portion.take(2, -3)));
        assert!(portion.take(5, 0));
        assert!(!portion.take(5, 0));
        budget.spend(&portion);
        assert_eq!(budget.sent.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn nobody_gets_more_than_they_asked_for() {
        let budget = ChunkBudget::default();
        let mut portion = budget.portion(3);
        assert_eq!((0..9).filter(|_| portion.take(0, 0)).count(), 3);
        assert!(portion.is_empty());
    }
}
