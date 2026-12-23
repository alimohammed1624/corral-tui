//! One editable prompt for Switch and all rename targets. 'at' is a byte
//! offset and always lies on an extended grapheme boundary.
use super::*;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Default)]
pub(super) struct Editor {
    text: String,
    at: usize,
    pub selected: bool,
    pub touched: bool,
    original: Option<String>,
    limit: Option<usize>,
    clipped: bool,
    edited: bool,
}
impl std::ops::Deref for Editor {
    type Target = str;
    fn deref(&self) -> &str {
        &self.text
    }
}
impl Editor {
    fn sanitize(text: &str) -> String {
        text.replace("\r\n", "\n")
            .chars()
            .filter_map(|c| {
                if matches!(c, '\r' | '\n') {
                    Some(' ')
                } else {
                    (crate::printable(c) && c != '\u{10eeee}').then_some(c)
                }
            })
            .collect()
    }
    pub fn pending(limit: Option<usize>) -> Self {
        Self {
            limit,
            ..Self::default()
        }
    }
    pub fn select(name: &str, limit: Option<usize>) -> Self {
        let text = Self::sanitize(name);
        Self {
            at: text.len(),
            original: Some(name.into()),
            text,
            limit,
            selected: true,
            ..Self::default()
        }
    }
    pub fn external_change(&self, current: Option<&str>) -> bool {
        self.original
            .as_deref()
            .zip(current)
            .is_some_and(|(old, new)| old != new)
    }
    pub fn changed(&self) -> bool {
        self.edited
            && self
                .original
                .as_deref()
                .is_none_or(|old| Self::sanitize(old).trim() != self.trim())
    }
    pub fn reached_limit(&self) -> Option<usize> {
        self.limit
            .filter(|&n| self.clipped || self.trim().chars().count() >= n)
    }
    pub fn over_limit(&self) -> bool {
        self.limit.is_some_and(|n| self.trim().chars().count() > n)
    }
    fn left(&self) -> usize {
        self.text[..self.at]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i)
    }
    fn right(&self) -> usize {
        self.at
            + self.text[self.at..]
                .graphemes(true)
                .next()
                .map_or(0, str::len)
    }
    fn previous_word(&self) -> usize {
        self.text[..self.at]
            .grapheme_indices(true)
            .rev()
            .skip_while(|(_, s)| s.trim().is_empty())
            .take_while(|(_, s)| !s.trim().is_empty())
            .last()
            .map_or(0, |(i, _)| i)
    }
    fn next_word(&self) -> usize {
        let mut seen = false;
        for (i, s) in self.text[self.at..].grapheme_indices(true) {
            if s.trim().is_empty() {
                if seen {
                    return self.at + i;
                }
            } else {
                seen = true;
            }
        }
        self.len()
    }
    fn align(&mut self) {
        // Inserting or deleting a joiner may merge the clusters on either side.
        self.at = self
            .text
            .grapheme_indices(true)
            .find(|(i, _)| *i >= self.at)
            .map_or(self.len(), |(i, _)| i);
    }
    pub fn insert(&mut self, text: &str) {
        let safe = Self::sanitize(text);
        if safe.is_empty() {
            return;
        }
        if self.selected {
            self.text.clear();
            self.at = 0;
        }
        self.selected = false;
        self.touched = true;
        // Trim only for counting. An internal space costs one scalar,
        // a leading/trailing space costs none. Choose a whole cluster prefix.
        let room = 65536usize.saturating_sub(self.len());
        let fits = |n: usize| {
            n <= room
                && self.limit.is_none_or(|limit| {
                    let (left, right) = self.text.split_at(self.at);
                    format!("{left}{}{right}", &safe[..n])
                        .trim()
                        .chars()
                        .count()
                        <= limit
                })
        };
        let len = if fits(safe.len()) {
            safe.len()
        } else {
            let ends: Vec<_> = safe
                .grapheme_indices(true)
                .map(|(start, g)| start + g.len())
                .collect();
            let count = ends.partition_point(|&n| fits(n));
            ends[..count].last().copied().unwrap_or(0)
        };
        self.clipped = len < safe.len();
        self.edited |= len > 0;
        self.text.insert_str(self.at, &safe[..len]);
        self.at += len;
        self.align();
    }
    pub fn display(&self, width: usize) -> String {
        if self.selected {
            return format!("› {}▏", view::middle(&self.text, width.saturating_sub(3)));
        }
        let (before, after) = self.text.split_at(self.at);
        let mut start = before.len();
        for (index, _) in before.grapheme_indices(true).rev() {
            if before[index..].width() > width.saturating_sub(3) {
                break;
            }
            start = index;
        }
        format!("› {}▏{after}", &before[start..])
    }
    pub fn key(&mut self, key: &input::Key, switch: bool) -> Option<K> {
        let event = key.ui(false);
        let plain = event.modifiers - Mod::SHIFT;
        let ctrl = event.modifiers == Mod::CONTROL;
        let alt = event.modifiers == Mod::ALT;
        let code = if ctrl || alt {
            key.ui(true).code
        } else {
            event.code
        };
        let action = match code {
            K::Char('c') if ctrl => return Some(K::Esc),
            K::Left | K::Right if switch && event.modifiers == Mod::SHIFT => return Some(code),
            K::Char('n') if switch && ctrl => return Some(K::Down),
            K::Char('p') if switch && ctrl => return Some(K::Up),
            K::Char('a') if ctrl => K::Home,
            K::Char('e') if ctrl => K::End,
            K::Char('b') if ctrl => K::Left,
            K::Char('f') if ctrl => K::Right,
            K::Char('h') if ctrl => K::Backspace,
            K::Char('w' | 'u' | 'k') if ctrl => code,
            K::Char('b' | 'f') if alt => code,
            K::Backspace if alt => K::Char('w'),
            _ if !plain.is_empty() => return None,
            K::Esc | K::Enter | K::Up | K::Down | K::Tab => return Some(code),
            K::Left | K::Right | K::Home | K::End | K::Backspace | K::Delete => code,
            K::Char(c) => {
                if !key.text.is_empty() {
                    self.insert(&key.text);
                } else {
                    self.insert(&c.to_string());
                }
                return None;
            }
            _ => return None,
        };
        let selected = std::mem::take(&mut self.selected);
        self.touched = true;
        let (from, to) = match action {
            K::Home => {
                self.at = 0;
                return None;
            }
            K::End => {
                self.at = self.len();
                return None;
            }
            K::Left => {
                self.at = self.left();
                return None;
            }
            K::Right => {
                self.at = self.right();
                return None;
            }
            K::Char('b') => {
                self.at = self.previous_word();
                return None;
            }
            K::Char('f') => {
                self.at = self.next_word();
                return None;
            }
            K::Char('w') => (self.previous_word(), self.at),
            K::Char('u') => (0, self.at),
            K::Char('k') => (self.at, self.len()),
            _ if selected => (0, self.len()),
            K::Backspace => (self.left(), self.at),
            K::Delete => (self.at, self.right()),
            _ => return None,
        };
        self.clipped = false;
        self.edited |= from != to;
        self.text.replace_range(from..to, "");
        self.at = from;
        self.align();
        None
    }
}
