//! The UI's melodies (ZephCore `buzzer.h` and `ui_task.c`, RTTTL turned into notes by hand) and the
//! arithmetic to play them by toggling the PAM8904 input.

/// One note: frequency in Hz (0 = rest) and length in milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Note {
    /// Frequency, Hz; 0 is a rest.
    pub hz: u16,
    /// Length, ms.
    pub ms: u16,
}

const fn n(hz: u16, ms: u16) -> Note {
    Note { hz, ms }
}

/// `b=200` sixteenth chirp (c7) and rest.
const C: Note = n(2093, 75);
const R: Note = n(0, 75);

/// Startup: `16c6,16e6,8g6` at b=160.
pub static STARTUP: [Note; 3] = [n(1047, 94), n(1319, 94), n(1568, 188)];
/// Shutdown: `8g5,16e5,16c5` at b=100.
pub static SHUTDOWN: [Note; 3] = [n(784, 300), n(659, 150), n(523, 150)];
/// Contact message: `32e,32g,32b,16c7` at b=200, octave 6.
pub static MSG_CONTACT: [Note; 4] = [n(1319, 37), n(1568, 37), n(1976, 37), n(2093, 75)];
/// Channel (and room) message: `32g#,32c#` at b=120, octave 6.
pub static MSG_CHANNEL: [Note; 2] = [n(1661, 62), n(1109, 62)];
/// ACK: `c` at 32nd, b=120, octave 8.
pub static ACK: [Note; 1] = [n(4186, 31)];
/// Advert sent: chirp, rest, chirp.
pub static BEEP_2: [Note; 3] = [C, R, C];
/// Buzzer turned on: three chirps then a high note.
pub static BUZZER_ON: [Note; 8] = [C, R, C, R, C, R, R, n(2637, 150)];
/// Buzzer turned off: three chirps then a low note.
pub static BUZZER_OFF: [Note; 8] = [C, R, C, R, C, R, R, n(784, 150)];
/// LEDs turned on: five chirps then a high note.
pub static LED_ON: [Note; 12] = [C, R, C, R, C, R, C, R, C, R, R, n(2637, 150)];
/// LEDs turned off: five chirps then a low note.
pub static LED_OFF: [Note; 12] = [C, R, C, R, C, R, C, R, C, R, R, n(784, 150)];

/// GPS switched on: four chirps then a high note (`gon`).
pub static GPS_ON: [Note; 10] = [C, R, C, R, C, R, C, R, R, n(2637, 150)];
/// GPS switched off: four chirps then a low note (`gof`).
pub static GPS_OFF: [Note; 10] = [C, R, C, R, C, R, C, R, R, n(784, 150)];

/// Find-me alarm, one 2 s cycle to repeat: three 120 ms beeps at 2700 Hz (near the piezo's
/// resonance, so loud) with 80 ms between them, then a 1400 ms rest. The tone is on 18% of the
/// time.
pub static FIND_ALARM: [Note; 7] = [
    n(2700, 120),
    n(0, 80),
    n(2700, 120),
    n(0, 80),
    n(2700, 120),
    n(0, 80),
    n(0, 1400),
];

/// Half a period in microseconds, the time between input toggles; `None` for a rest.
pub fn half_period_us(hz: u16) -> Option<u32> {
    (hz > 0).then(|| 500_000 / u32::from(hz))
}

/// How many half periods fill `note` (each toggles the pin once); 0 for a rest.
pub fn toggles(note: Note) -> u32 {
    match half_period_us(note.hz) {
        Some(h) => u32::from(note.ms) * 1000 / h,
        None => 0,
    }
}

/// Total length of a melody, ms.
pub fn duration_ms(m: &[Note]) -> u32 {
    m.iter().map(|x| u32::from(x.ms)).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_periods_and_toggles() {
        assert_eq!(half_period_us(0), None);
        assert_eq!(half_period_us(1000), Some(500));
        assert_eq!(toggles(n(1000, 10)), 20);
        assert_eq!(toggles(n(0, 500)), 0);
        // The highest note still has a half period the 32 kHz timer can resolve (about 30 us).
        assert!(half_period_us(4186).unwrap() >= 100);
    }

    #[test]
    fn find_alarm_is_a_two_second_cycle_at_18_percent() {
        assert_eq!(duration_ms(&FIND_ALARM), 2000);
        let tone: u32 = FIND_ALARM
            .iter()
            .filter(|x| x.hz > 0)
            .map(|x| u32::from(x.ms))
            .sum();
        assert_eq!(tone, 360);
        assert_eq!(FIND_ALARM.iter().filter(|x| x.hz == 2700).count(), 3);
        // Every note ends in a whole number of toggles within a few percent of its length.
        let toggles = toggles(FIND_ALARM[0]);
        assert_eq!(toggles, 648);
        assert!(half_period_us(2700).unwrap() >= 100);
    }

    #[test]
    fn melodies_match_their_rtttl() {
        assert_eq!(duration_ms(&STARTUP), 376);
        assert_eq!(duration_ms(&MSG_CONTACT), 186);
        assert_eq!(duration_ms(&BEEP_2), 225);
        // Chirp counts: 2, 3, 5 chirps before the final note.
        let chirps = |m: &[Note]| m.iter().filter(|x| x.hz == 2093).count();
        assert_eq!(
            (chirps(&BEEP_2), chirps(&BUZZER_ON), chirps(&LED_ON)),
            (2, 3, 5)
        );
        assert!(BUZZER_ON.last().unwrap().hz > BUZZER_OFF.last().unwrap().hz);
        assert_eq!(LED_ON.len(), LED_OFF.len());
        assert_eq!(chirps(&GPS_ON), 4);
        assert_eq!(GPS_ON.len(), GPS_OFF.len());
        assert!(GPS_ON.last().unwrap().hz > GPS_OFF.last().unwrap().hz);
    }
}
