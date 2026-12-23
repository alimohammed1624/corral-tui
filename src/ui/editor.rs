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
}
impl std::ops::Deref for Editor {
    type Target = str;
    fn deref(&self) -> &str {
        &self.text
    }
}
impl Editor {
    pub fn select(name: &str) -> Self {
        let mut field = Self::default();
        field.insert(name);
        field.selected = true;
        field.touched = false;
        field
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
        let safe = clean(text);
        if safe.is_empty() {
            return;
        }
        if self.selected {
            self.text.clear();
            self.at = 0;
        }
        self.selected = false;
        self.touched = true;
        let remaining = EDIT_LIMIT.saturating_sub(self.chars().count());
        let mut n = 0;
        let mut len = 0;
        for cluster in safe.graphemes(true) {
            n += cluster.chars().count();
            if n > remaining {
                break;
            }
            len += cluster.len();
        }
        self.text.insert_str(self.at, &safe[..len]);
        self.at += len;
        self.align();
    }
    pub fn display(&self, width: usize) -> String {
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
        self.text.replace_range(from..to, "");
        self.at = from;
        self.align();
        None
    }
}
