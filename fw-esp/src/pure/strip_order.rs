//! The order in which the strips of a picture are rendered and sent (`tdeck::strips`).
//!
//! With two buffers the next strip is rendered while the current one is being sent:
//! render A, start A, render B, finish A, start B, render A, finish B, ... With one buffer each
//! strip is rendered, started and finished before the next.
//!
//! What always holds: at most one strip is being sent, a buffer is never rendered while it is being
//! sent, the strips are sent once each and in the order they were rendered, and nothing is being
//! sent when the order is [`Step::Done`].

/// One of the two strip buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    /// The first buffer, the only one when there is just one.
    A,
    /// The second buffer.
    B,
}

impl Slot {
    /// The slot's place in an array of two.
    pub const fn index(self) -> usize {
        match self {
            Slot::A => 0,
            Slot::B => 1,
        }
    }

    const fn other(self) -> Self {
        match self {
            Slot::A => Slot::B,
            Slot::B => Slot::A,
        }
    }
}

/// What to do next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Render the next strip into this buffer.
    Render(Slot),
    /// Start sending the strip that was rendered last, which is in this buffer.
    Start(Slot),
    /// Wait until this buffer has been sent.
    Finish(Slot),
    /// Every strip has been sent.
    Done,
}

/// Where a picture is in its order of steps.
#[derive(Debug)]
pub struct StripOrder {
    /// Two buffers, not one.
    two: bool,
    /// The buffer the next strip is rendered into.
    next: Slot,
    /// Rendered, and not started yet.
    rendered: Option<Slot>,
    /// Being sent.
    sending: Option<Slot>,
}

impl StripOrder {
    /// The order for a new picture, with two buffers or with one.
    pub const fn new(two: bool) -> Self {
        Self {
            two,
            next: Slot::A,
            rendered: None,
            sending: None,
        }
    }

    /// The next step, which the caller does before it asks again. `more`: there is a strip left to
    /// render.
    pub fn step(&mut self, more: bool) -> Step {
        // The bus takes one strip at a time: the one before goes out first.
        if let Some(slot) = self.rendered {
            return match self.sending.take() {
                Some(before) => Step::Finish(before),
                None => {
                    self.rendered = None;
                    self.sending = Some(slot);
                    Step::Start(slot)
                }
            };
        }
        if more && (self.two || self.sending.is_none()) {
            let slot = self.next;
            if self.two {
                self.next = slot.other();
            }
            self.rendered = Some(slot);
            return Step::Render(slot);
        }
        self.sending.take().map_or(Step::Done, Step::Finish)
    }
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use super::Slot::{A, B};
    use super::Step::{Done, Finish, Render, Start};
    use super::*;

    /// The steps for `strips` strips, up to and with the first `Done`.
    fn steps(strips: usize, two: bool) -> Vec<Step> {
        let mut order = StripOrder::new(two);
        let mut left = strips;
        let mut out = Vec::new();
        loop {
            let step = order.step(left > 0);
            out.push(step);
            match step {
                Render(_) => left -= 1,
                Done => return out,
                _ => {}
            }
            assert!(out.len() <= 3 * strips, "no end");
        }
    }

    #[test]
    fn two_buffers_overlap() {
        assert_eq!(steps(0, true), [Done]);
        assert_eq!(steps(1, true), [Render(A), Start(A), Finish(A), Done]);
        assert_eq!(
            steps(2, true),
            [
                Render(A),
                Start(A),
                Render(B),
                Finish(A),
                Start(B),
                Finish(B),
                Done
            ]
        );
        assert_eq!(
            steps(3, true),
            [
                Render(A),
                Start(A),
                Render(B),
                Finish(A),
                Start(B),
                Render(A),
                Finish(B),
                Start(A),
                Finish(A),
                Done
            ]
        );
    }

    #[test]
    fn one_buffer_goes_strip_by_strip() {
        for strips in [0, 1, 2, 3, 40] {
            let mut want = [Render(A), Start(A), Finish(A)].repeat(strips);
            want.push(Done);
            assert_eq!(steps(strips, false), want);
        }
    }

    /// Plays the steps on two buffers that hold the number of a strip.
    #[test]
    fn every_strip_is_sent_once_in_order_and_no_buffer_is_touched_while_sent() {
        for two in [false, true] {
            for strips in [0, 1, 2, 3, 40] {
                let mut holds = [None; 2];
                let mut sending = None;
                let (mut rendered, mut sent) = (0, Vec::new());
                for step in steps(strips, two) {
                    match step {
                        Render(slot) => {
                            assert!(two || slot == A);
                            assert_ne!(sending, Some(slot), "rendered while it is sent");
                            assert_eq!(holds[slot.index()], None, "rendered over an unsent strip");
                            holds[slot.index()] = Some(rendered);
                            rendered += 1;
                        }
                        Start(slot) => {
                            assert_eq!(sending, None, "two strips at once");
                            sending = Some(slot);
                        }
                        Finish(slot) => {
                            assert_eq!(sending.take(), Some(slot));
                            sent.push(holds[slot.index()].take().expect("a rendered strip"));
                        }
                        Done => assert_eq!(sending, None, "done with a strip under way"),
                    }
                }
                assert_eq!(sent, (0..strips).collect::<Vec<_>>());
            }
        }
    }

    #[test]
    fn done_stays_done() {
        let mut order = StripOrder::new(true);
        assert_eq!(order.step(false), Done);
        assert_eq!(order.step(false), Done);
    }
}
