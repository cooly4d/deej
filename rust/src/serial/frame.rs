//! Turns lines from the board into slider moves.

use crate::config::Config;
use crate::info;
use crate::logger::Logger;
use crate::types::SliderMoveEvent;
use crate::util::{normalize_scalar, significantly_different};

/// Parses `12|1023|0\r\n` into reusable storage. Returns false, leaving `values` unspecified, if
/// any field is malformed or outside the Arduino ADC range: half a frame is worse than none.
fn parse_sliders(line: &[u8], values: &mut Vec<u16>) -> bool {
    values.clear();
    let Some(fields) = line.strip_suffix(b"\r\n") else {
        return false;
    };
    for field in fields.split(|&c| c == b'|') {
        if !matches!(field.len(), 1..=4) || !field.iter().all(u8::is_ascii_digit) {
            return false;
        }
        let value = field.iter().fold(0, |n, c| n * 10 + u16::from(c - b'0'));
        if value > 1023 {
            return false;
        }
        values.push(value);
    }
    true
}

#[derive(Default)]
pub struct Sliders {
    raw: Vec<u16>,
    /// Last reported values. Empty until the first frame and after a reset.
    current: Vec<f32>,
}

impl Sliders {
    /// Makes the next frame report every slider.
    pub fn reset(&mut self) {
        self.current.clear();
    }

    /// Calls `on_move` for each slider that moved, until it returns false.
    pub fn handle_line(
        &mut self,
        line: &[u8],
        config: &Config,
        logger: &Logger,
        mut on_move: impl FnMut(SliderMoveEvent) -> bool,
    ) {
        if !parse_sliders(line, &mut self.raw) {
            return;
        }
        if self.raw.len() != self.current.len() {
            info!(logger, "Detected sliders", "amount" => self.raw.len());
            self.current.clear();
            self.current.resize(self.raw.len(), -1.0);
        }
        for (slider_id, (&raw, current)) in self.raw.iter().zip(&mut self.current).enumerate() {
            let mut value = normalize_scalar(f32::from(raw) / 1023.0);
            if config.invert_sliders {
                value = 1.0 - value;
            }
            // Ignore jitter.
            if !significantly_different(*current, value, &config.noise_reduction) {
                continue;
            }
            *current = value;
            if !on_move(SliderMoveEvent {
                slider_id,
                percent_value: value,
            }) {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_malformed_frames() {
        let bad = [
            "",
            "\r\n",
            "12|\r\n",
            "|3\r\n",
            "12|1024\r\n",
            "8|4x\r\n",
            "12\n",
            "00001\r\n",
            "1||2\r\n",
            "1\r2\r\n",
            "-1\r\n",
            "99999\r\n",
        ];
        for line in bad {
            assert!(
                !parse_sliders(line.as_bytes(), &mut Vec::new()),
                "accepted {line:?}"
            );
        }
        let mut values = vec![7];
        assert!(parse_sliders(b"0|0012|1023\r\n", &mut values));
        assert_eq!(values, [0, 12, 1023]);
    }

    #[test]
    fn reports_real_moves_only() {
        let mut sliders = Sliders::default();
        let mut config = Config::default();
        let mut moves = |line: &str, config: &Config, reset: bool| {
            if reset {
                sliders.reset();
            }
            let mut moves = Vec::new();
            sliders.handle_line(line.as_bytes(), config, &Logger::nop(), |event| {
                moves.push((event.slider_id, event.percent_value));
                true
            });
            moves
        };
        assert_eq!(moves("0|1023\r\n", &config, false), [(0, 0.0), (1, 1.0)]);
        assert_eq!(moves("1|1023\r\n", &config, false), []);
        assert_eq!(moves("555|bad\r\n", &config, false), []);
        assert_eq!(moves("0|512\r\n", &config, false), [(1, 0.5)]);
        assert_eq!(
            moves("0|512|0\r\n", &config, false),
            [(0, 0.0), (1, 0.5), (2, 0.0)]
        );
        config.invert_sliders = true;
        assert_eq!(
            moves("0|1023|0\r\n", &config, true),
            [(0, 1.0), (1, 0.0), (2, 1.0)]
        );
    }
}
