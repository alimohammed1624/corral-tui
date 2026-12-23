//! Core's first DATA starts with CAN + a soft reset. It finishes restoring
//! the screen and input modes with DECRST/DECSET 9001 (then status reports
//! and an optional partial VT sequence). Recovery paints request no history.
//! Never scan for the signature in live data, even after a viewer falls behind.
pub(crate) const START: &[u8] = b"\x18\x1b[!p\x1b[?2026l\x1b[?9l\x1b[?1000l";
const END: &[u8] = b"\x1b[?9001";
const RESET: &[u8] = b"\x1b[0m\r";
const CLEAR: &[u8] = b"\x1b[H\x1b[2J\x1b[3g";

#[derive(Default)]
pub(crate) struct Paint {
    start: usize,
    end: usize,
    tabs: usize,
    reset: usize,
    feeds: usize,
    suffix: usize,
    pub done: bool,
}

impl Paint {
    pub fn finish(&mut self, rows: u16) -> Vec<u8> {
        self.done = true;
        if self.feeds == usize::from(rows) + 1 {
            [b"\n".as_slice(), &CLEAR[..self.suffix]].concat()
        } else {
            Vec::new()
        }
    }

    // The credit window belongs to Stream and counts unmodified frame bytes.
    // Emit the first rows LFs immediately. Hold at most the surplus LF and
    // the short clear prefix, so a partial match never stalls the wire.
    pub fn filter(&mut self, bytes: Vec<u8>, rows: u16) -> Vec<u8> {
        if self.done {
            return bytes;
        }
        let mut out = Vec::with_capacity(bytes.len());
        for (i, &b) in bytes.iter().enumerate() {
            if self.start < START.len() {
                if b != START[self.start] {
                    self.done = true;
                    out.extend_from_slice(&bytes[i..]);
                    break;
                }
                self.start += 1;
            }
            if self.end == END.len() && matches!(b, b'h' | b'l') {
                self.done = true;
                out.extend_from_slice(&bytes[i..]);
                break;
            }
            // Require the formatter's screen prologue first. Text in a
            // history cell cannot inject a CSI, and core appends the title
            // and program records outside the formatted screen.
            const TABS: &[u8] = b"\x1b[3g";
            if self.tabs == TABS.len() {
                self.end = advance(END, self.end, b);
                // History always precedes the first screen tab reset. Even
                // on a core omitting 9001, never edit anything after it.
                out.push(b);
                continue;
            } else {
                self.tabs = advance(TABS, self.tabs, b);
            }
            if self.reset == RESET.len() {
                if self.feeds <= usize::from(rows) && b == b'\n' {
                    self.feeds += 1;
                    if self.feeds <= usize::from(rows) {
                        out.push(b);
                    }
                    continue;
                }
                if self.feeds == usize::from(rows) + 1 {
                    if b == CLEAR[self.suffix] {
                        self.suffix += 1;
                        if self.suffix == CLEAR.len() {
                            out.extend_from_slice(CLEAR);
                            self.reset = 0;
                            self.suffix = 0;
                            self.feeds = 0;
                        }
                        continue;
                    }
                    out.push(b'\n');
                    out.extend_from_slice(&CLEAR[..self.suffix]);
                }
                self.feeds = 0;
                self.suffix = 0;
            }
            self.reset = advance(RESET, self.reset, b);
            out.push(b);
        }
        out
    }
}

fn advance(pattern: &[u8], index: usize, b: u8) -> usize {
    if pattern.get(index) == Some(&b) {
        index + 1
    } else {
        usize::from(b == pattern[0])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exact_initial_history_padding_is_corrected_across_every_split() {
        for history in [
            b"1".as_slice(),
            b"1\r\n2\r\n3",
            b"1\r\n2\r\n3\r\n4",
            b"last\r\n",
            b"wrapped across the boundary",
        ] {
            for count in [0, 2, 3, 4, 5] {
                for suffix in [CLEAR, b"\x1b[H", b"\x1b[H\x1b[2J\x1b[4g"] {
                    let make = |n| {
                        [
                            START,
                            history,
                            RESET,
                            &vec![b'\n'; n],
                            suffix,
                            b"\x1b[?1049h\x1b[3g",
                            END,
                            b"l",
                        ]
                        .concat()
                    };
                    let input = make(count);
                    let expected = make(if count == 4 && suffix == CLEAR {
                        3
                    } else {
                        count
                    });
                    for split in 0..=input.len() {
                        let mut p = Paint::default();
                        let mut got = p.filter(input[..split].to_vec(), 3);
                        got.extend(p.filter(input[split..].to_vec(), 3));
                        assert_eq!(got, expected);
                        assert!(p.done);
                        assert_eq!(p.filter(make(4), 3), make(4));
                    }
                }
            }
        }
    }

    #[test]
    fn no_history_and_unrecognized_streams_are_untouched() {
        for bytes in [
            [START, CLEAR, END, b"h"].concat(),
            [b"text".as_slice(), RESET, b"\n\n\n\n", CLEAR].concat(),
        ] {
            let mut p = Paint::default();
            assert_eq!(p.filter(bytes.clone(), 3), bytes);
            assert!(p.done);
        }
    }
}
