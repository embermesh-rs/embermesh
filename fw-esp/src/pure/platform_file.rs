//! The small files of the handheld that its mesh loop writes, one in a turn: which comes first, and
//! whether the next one has to be asked for.

/// A file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlatformFile {
    /// The card rollback counters (`/sd_ctr`).
    Counters,
    /// The update settings (`/handheld_ota`).
    Settings,
    /// The bonds trusted for Bluetooth updates (`/ble_ota_trust`).
    Trust,
    /// An app the owner has allowed (`/lua_ok0` to `/lua_okf`).
    Approval,
    /// The volume of apps (`/tdeck_snd`).
    Sound,
}

impl PlatformFile {
    /// The first one that waits is written first.
    const ORDER: [Self; 5] = [
        Self::Counters,
        Self::Settings,
        Self::Trust,
        Self::Approval,
        Self::Sound,
    ];

    /// The file to write now, and what `take` gave for it. `take` is asked for one after the other until
    /// it has something.
    pub fn next<T>(mut take: impl FnMut(Self) -> Option<T>) -> Option<(Self, T)> {
        Self::ORDER.into_iter().find_map(|f| Some((f, take(f)?)))
    }

    /// Whether the loop is to turn once more right after this file was written, for one that waits behind
    /// it: the loop's own next turn may be ten seconds away. Not after a failed write, which would be tried
    /// again at once, for ever. The approvals see to it themselves, and nothing comes after the volume.
    pub fn turn_again(self, ok: bool) -> bool {
        ok && matches!(self, Self::Counters | Self::Settings | Self::Trust)
    }
}

#[cfg(test)]
mod tests {
    use super::PlatformFile::{self, Approval, Counters, Settings, Sound, Trust};
    use std::vec::Vec;

    /// Lets the loop turn until it would sleep. The files written, in order; the write of `fails` never
    /// works, and leaves it waiting.
    fn turns(mut waiting: Vec<PlatformFile>, fails: Option<PlatformFile>) -> Vec<PlatformFile> {
        let mut tried = Vec::new();
        loop {
            let next = PlatformFile::next(|f| {
                let i = waiting.iter().position(|w| *w == f)?;
                Some(waiting.remove(i))
            });
            let Some((file, taken)) = next else {
                return tried;
            };
            assert_eq!(file, taken);
            tried.push(file);
            let ok = fails != Some(file);
            if !ok {
                waiting.push(file);
            }
            if !file.turn_again(ok) {
                return tried;
            }
        }
    }

    #[test]
    fn the_volume_does_not_wait_behind_the_others() {
        assert_eq!(
            turns([Sound, Trust, Settings, Counters].into(), None),
            [Counters, Settings, Trust, Sound]
        );
        for first in [Counters, Settings, Trust] {
            assert_eq!(turns([Sound, first].into(), None), [first, Sound]);
            assert_eq!(turns([first].into(), None), [first]);
        }
        assert_eq!(turns([Sound, Approval].into(), None), [Approval]);
        assert_eq!(turns(Vec::new(), None), []);
    }

    #[test]
    fn a_write_that_fails_is_not_repeated_at_once() {
        for file in PlatformFile::ORDER {
            assert_eq!(turns([Sound, file].into(), Some(file))[..], [file][..]);
        }
    }

    #[test]
    fn nothing_is_taken_after_the_first() {
        let mut asked = Vec::new();
        let got = PlatformFile::next(|f| {
            asked.push(f);
            (f == Settings).then_some(7)
        });
        assert_eq!(
            (got, asked),
            (Some((Settings, 7)), [Counters, Settings].into())
        );
    }
}
