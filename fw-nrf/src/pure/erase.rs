//! What the fault console's `erase` says after it cleared the bond store and `/lfs`. Pure.

/// A part of the flash that `erase` clears.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    /// The bond store.
    Bonds,
    /// `/lfs`.
    Lfs,
}

/// What an `erase` did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Erased {
    /// The parts with a page that could not be erased.
    failed: [bool; 2],
}

impl Erased {
    /// A page of `part` could not be erased.
    pub fn failed(&mut self, part: Part) {
        self.failed[part as usize] = true;
    }

    /// What the owner is told.
    #[inline(never)]
    pub fn report(&self) -> Report {
        let mut out = Report::new();
        // It has room for the longest one, which a test checks.
        let mut say = |on: bool, s: &str| {
            if on {
                let _ = out.push_str(s);
            }
        };
        let [bonds, lfs] = self.failed;
        let ok = !(bonds || lfs);
        say(ok, "erased bonds and /lfs");
        say(!ok, "erase failed, data is left in:");
        say(bonds, " bonds");
        say(lfs, " /lfs");
        say(true, "; /ext was kept\r\n> ");
        out
    }
}

/// The text of [`Erased::report`].
pub type Report = heapless::String<128>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_names_every_part_that_failed() {
        let with = |parts: &[Part]| {
            let mut e = Erased::default();
            for p in parts {
                e.failed(*p);
            }
            e.report()
        };
        assert_eq!(with(&[]), "erased bonds and /lfs; /ext was kept\r\n> ");
        assert_eq!(
            with(&[Part::Bonds]),
            "erase failed, data is left in: bonds; /ext was kept\r\n> "
        );
        assert_eq!(
            with(&[Part::Lfs, Part::Lfs]),
            "erase failed, data is left in: /lfs; /ext was kept\r\n> "
        );
        // The longest one is whole.
        assert_eq!(
            with(&[Part::Lfs, Part::Bonds]),
            "erase failed, data is left in: bonds /lfs; /ext was kept\r\n> "
        );
    }
}
