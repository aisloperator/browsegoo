//! Stops scroll events going round between the browser and a page without end.
//!
//! WebKitGTK puts a scroll event that a page didn't use, such as at the end of
//! the page, back in GTK's queue, for a widget around the page to use instead.
//! It marks the event so that when it comes back, it's passed on rather than
//! sent to the page again. But that mark can be lost in two ways, and then the
//! page gets the event again, gives it back again, and so on:
//!
//! - WebKit looks for the mark from its handler for GTK's start of a scroll as
//!   well as for the scroll itself, and the first one clears it, so the second
//!   sends the event to the page again (issue #40).
//! - GTK merges the smooth scroll events at the end of its queue into one new
//!   event, with their deltas added up. When the event WebKit gave back is
//!   merged with a new one, WebKit doesn't recognize the result, and sends it
//!   to the page, which can't use it either, so it's given back and merged
//!   with the next one, and so on. TrackPoint scrolling sends events often
//!   enough for this to go on as long as the scrolling does. At the end of a
//!   page, the scrolling down that the page can't use then piles up in that
//!   one event, so scrolling back up does nothing until it has made up for
//!   all of it: several seconds of scrolling (issue #43).
//!
//! Scrolling with a TrackPoint on X11, where each still moment ends a scroll,
//! starts such loops, which together can keep the browser's main thread and
//! the page busy for minutes, so that the page doesn't scroll or answer clicks.
//!
//! So an event that arrives more often than it can legitimately come back is
//! dropped before it reaches the page, and so is a new event made by merging
//! one that has already been delivered. That loses the deltas of the new
//! event merged with it, which is at most one small step of scrolling.

use std::collections::HashMap;

use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;

/// The most times the same event can be delivered: the first time, and back
/// once for each of the two times WebKit can send it to the page.
const MOST_DELIVERIES: u32 = 3;
/// How long, in event time, delivered events are remembered for. WebKit gives
/// an event back only once the page has answered, which can take a while when
/// the page is busy.
const REMEMBERED_MS: u32 = 60_000;
/// How often, in event time, to forget events delivered too long ago.
const FORGET_EVERY_MS: u32 = 1000;

/// One of the scroll events that a delivered event is made of: its time and
/// the bits of its deltas.
type Part = (u32, u64, u64);

/// The parts of a scroll event with `time` and `deltas` and the given
/// `history`, which GTK gives an event made by merging others, one entry for
/// each of them.
pub fn parts(time: u32, deltas: (f64, f64), history: &[gdk::TimeCoord]) -> Vec<Part> {
    use glib::translate::IntoGlib;

    if history.is_empty() {
        return vec![(time, deltas.0.to_bits(), deltas.1.to_bits())];
    }
    history
        .iter()
        .map(|coord| {
            let axes = coord.axes();
            (
                coord.time(),
                axes[gdk::AxisUse::DeltaX.into_glib() as usize].to_bits(),
                axes[gdk::AxisUse::DeltaY.into_glib() as usize].to_bits(),
            )
        })
        .collect()
}

/// Whether to let a scroll event through.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Deliver,
    /// The same event has come round too often.
    CameRound,
    /// A new event, merged from one already delivered.
    Merged,
}

/// Remembers the scroll events delivered.
#[derive(Default)]
pub struct Deliveries {
    /// By the event's address: its time, and how often it was delivered.
    counts: HashMap<usize, (u32, u32)>,
    /// The parts of the events delivered, with the time of the event.
    parts: HashMap<Part, u32>,
    newest: u32,
    forgotten: u32,
}

impl Deliveries {
    /// Records a delivery of the event at `address` with `time`, made of
    /// `parts`, and says whether to let it through.
    pub fn deliver(&mut self, address: usize, time: u32, parts: &[Part]) -> Verdict {
        if time.wrapping_sub(self.newest) < u32::MAX / 2 {
            self.newest = time;
        }
        let newest = self.newest;
        if newest.wrapping_sub(self.forgotten) >= FORGET_EVERY_MS {
            self.forgotten = newest;
            let recent = |time: &u32| newest.wrapping_sub(*time) <= REMEMBERED_MS;
            self.counts.retain(|_, (time, _)| recent(time));
            self.parts.retain(|_, time| recent(time));
        }
        // The same event, rather than a new one at a freed one's address.
        if let Some((seen_time, count)) = self.counts.get_mut(&address)
            && *seen_time == time
        {
            *count += 1;
            return if *count <= MOST_DELIVERIES {
                Verdict::Deliver
            } else {
                Verdict::CameRound
            };
        }
        // A new event, but one already delivered is part of it.
        if parts.iter().any(|part| self.parts.contains_key(part)) {
            return Verdict::Merged;
        }
        self.counts.insert(address, (time, 1));
        for part in parts {
            self.parts.insert(*part, time);
        }
        Verdict::Deliver
    }
}

/// Drops scroll events that come round too often, before they reach the pages
/// in `window`.
pub fn guard(window: &impl IsA<gtk::Widget>) {
    let deliveries = std::cell::RefCell::new(Deliveries::default());
    let controller = gtk::EventControllerLegacy::new();
    controller.set_propagation_phase(gtk::PropagationPhase::Capture);
    controller.connect_event(move |_, event| {
        let Some(scroll) = event.downcast_ref::<gdk::ScrollEvent>() else {
            return glib::Propagation::Proceed;
        };
        let address = scroll.as_ptr() as usize;
        let parts = parts(scroll.time(), scroll.deltas(), &scroll.history());
        match deliveries
            .borrow_mut()
            .deliver(address, scroll.time(), &parts)
        {
            Verdict::Deliver => glib::Propagation::Proceed,
            Verdict::CameRound => {
                crate::debug_stalls::log("dropped a scroll event that came round again");
                glib::Propagation::Stop
            }
            Verdict::Merged => {
                crate::debug_stalls::log(&format!(
                    "dropped a scroll event merged from {} with one that came round again",
                    parts.len()
                ));
                glib::Propagation::Stop
            }
        }
    });
    window.add_controller(controller);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(time: u32, dy: f64) -> Part {
        (time, 0f64.to_bits(), dy.to_bits())
    }

    #[test]
    fn an_event_coming_round_again_is_dropped() {
        let mut deliveries = Deliveries::default();
        let parts = [part(100, 1.0)];
        // Delivered, then back from the page twice.
        for _ in 0..3 {
            assert_eq!(deliveries.deliver(1, 100, &parts), Verdict::Deliver);
        }
        // Going round again.
        assert_eq!(deliveries.deliver(1, 100, &parts), Verdict::CameRound);
        assert_eq!(deliveries.deliver(1, 100, &parts), Verdict::CameRound);
    }

    #[test]
    fn other_events_are_let_through() {
        let mut deliveries = Deliveries::default();
        for _ in 0..3 {
            assert_eq!(
                deliveries.deliver(1, 100, &[part(100, 1.0)]),
                Verdict::Deliver
            );
        }
        // Another event, and a new one where a freed one was.
        assert_eq!(
            deliveries.deliver(2, 100, &[part(100, 2.0)]),
            Verdict::Deliver
        );
        assert_eq!(
            deliveries.deliver(1, 101, &[part(101, 1.0)]),
            Verdict::Deliver
        );
        assert_eq!(
            deliveries.deliver(1, 101, &[part(101, 1.0)]),
            Verdict::Deliver
        );
        // New events that GTK merged before any of them was delivered.
        let merged = [part(102, 1.0), part(103, 1.0)];
        assert_eq!(deliveries.deliver(3, 103, &merged), Verdict::Deliver);
    }

    #[test]
    fn an_event_merged_with_one_given_back_is_dropped() {
        let mut deliveries = Deliveries::default();
        assert_eq!(
            deliveries.deliver(1, 100, &[part(100, 1.0)]),
            Verdict::Deliver
        );
        // Given back by the page, and merged by GTK with a new one.
        let merged = [part(100, 1.0), part(110, -1.0)];
        assert_eq!(deliveries.deliver(2, 110, &merged), Verdict::Merged);
        // A merged event given back keeps its history when merged again.
        let merged = [part(120, 1.0), part(130, 1.0)];
        assert_eq!(deliveries.deliver(3, 130, &merged), Verdict::Deliver);
        let merged = [part(120, 1.0), part(130, 1.0), part(140, -1.0)];
        assert_eq!(deliveries.deliver(4, 140, &merged), Verdict::Merged);
        // The next new event is let through.
        assert_eq!(
            deliveries.deliver(5, 150, &[part(150, -1.0)]),
            Verdict::Deliver
        );
    }

    #[test]
    fn old_events_are_forgotten() {
        let mut deliveries = Deliveries::default();
        for address in 0..2000 {
            let time = address as u32;
            deliveries.deliver(address, time, &[part(time, 1.0)]);
        }
        deliveries.deliver(5000, REMEMBERED_MS + 1500, &[part(0, 2.0)]);
        assert!(deliveries.counts.len() < 1000);
        assert!(deliveries.parts.len() < 1000);
        // Event times can wrap around.
        let mut deliveries = Deliveries::default();
        assert_eq!(
            deliveries.deliver(1, u32::MAX - 5, &[part(u32::MAX - 5, 1.0)]),
            Verdict::Deliver
        );
        assert_eq!(deliveries.deliver(2, 3, &[part(3, 1.0)]), Verdict::Deliver);
        assert_eq!(deliveries.newest, 3);
    }
}
