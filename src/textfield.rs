//! 1行の入力欄 (カーソル移動つき)。検索・保存先フォルダ・ファイル名で使う。

use crossterm::event::{KeyCode, KeyModifiers};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Default)]
pub struct TextField {
    text: String,
    /// カーソルの位置 (バイト。常に文字の境目)
    cur: usize,
}

impl TextField {
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// 中身を入れ替えて、カーソルを末尾に置く
    pub fn set(&mut self, s: impl Into<String>) {
        self.text = s.into();
        self.cur = self.text.len();
    }

    pub fn clear(&mut self) {
        self.set(String::new());
    }

    fn prev(&self, i: usize) -> usize {
        self.text[..i].char_indices().next_back().map_or(0, |(j, _)| j)
    }

    fn next(&self, i: usize) -> usize {
        self.text[i..].chars().next().map_or(i, |c| i + c.len_utf8())
    }

    /// 前の単語の頭 (`sep` が区切り)
    fn word_left(&self, sep: fn(char) -> bool) -> usize {
        let before = &self.text[..self.cur];
        let end = before.trim_end_matches(sep).len();
        before[..end].rfind(sep).map_or(0, |i| i + before[i..].chars().next().map_or(1, char::len_utf8))
    }

    /// 次の単語の終わり
    fn word_right(&self, sep: fn(char) -> bool) -> usize {
        let after = &self.text[self.cur..];
        let skip = after.len() - after.trim_start_matches(sep).len();
        let rest = &after[skip..];
        self.cur + skip + rest.find(sep).unwrap_or(rest.len())
    }

    /// 編集のキーを処理する。処理したら true (Enter / Esc / Tab などは呼び出し側で)。
    /// `sep` は Ctrl-W や Ctrl-←→ の単語の区切り
    pub fn key(&mut self, code: KeyCode, mods: KeyModifiers, sep: fn(char) -> bool) -> bool {
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        let alt = mods.contains(KeyModifiers::ALT);
        match code {
            KeyCode::Left if ctrl || alt => self.cur = self.word_left(sep),
            KeyCode::Right if ctrl || alt => self.cur = self.word_right(sep),
            KeyCode::Left => self.cur = self.prev(self.cur),
            KeyCode::Right => self.cur = self.next(self.cur),
            KeyCode::Home => self.cur = 0,
            KeyCode::End => self.cur = self.text.len(),
            KeyCode::Backspace => {
                let p = self.prev(self.cur);
                self.text.replace_range(p..self.cur, "");
                self.cur = p;
            }
            KeyCode::Delete => {
                let n = self.next(self.cur);
                self.text.replace_range(self.cur..n, "");
            }
            KeyCode::Char(c) if ctrl => match c {
                'a' => self.cur = 0,
                'e' => self.cur = self.text.len(),
                'b' => self.cur = self.prev(self.cur),
                'f' => self.cur = self.next(self.cur),
                'h' => return self.key(KeyCode::Backspace, KeyModifiers::NONE, sep),
                'd' => return self.key(KeyCode::Delete, KeyModifiers::NONE, sep),
                // カーソルより前 / 後ろを消す
                'u' => {
                    self.text.replace_range(..self.cur, "");
                    self.cur = 0;
                }
                'k' => self.text.truncate(self.cur),
                'w' => {
                    let w = self.word_left(sep);
                    self.text.replace_range(w..self.cur, "");
                    self.cur = w;
                }
                _ => return false,
            },
            KeyCode::Char('b') if alt => self.cur = self.word_left(sep),
            KeyCode::Char('f') if alt => self.cur = self.word_right(sep),
            KeyCode::Char(_) if alt => return false,
            KeyCode::Char(c) => {
                self.text.insert(self.cur, c);
                self.cur += c.len_utf8();
            }
            _ => return false,
        }
        true
    }

    /// 幅 `width` の欄に出す部分と、その中でのカーソルの桁。
    /// 入りきらないときはカーソルが見えるよう左を削る
    pub fn view(&self, width: usize) -> (&str, u16) {
        let width = width.max(1);
        let mut start = 0;
        // カーソルの右に1桁空けておく
        while self.text[start..self.cur].width() + 1 > width && start < self.cur {
            start = self.next(start);
        }
        let mut end = self.cur;
        let mut w = self.text[start..self.cur].width();
        for c in self.text[self.cur..].chars() {
            w += c.width().unwrap_or(0);
            if w > width {
                break;
            }
            end += c.len_utf8();
        }
        (&self.text[start..end], self.text[start..self.cur].width() as u16)
    }
}

/// 空白で区切る (検索・ファイル名)
pub fn space(c: char) -> bool {
    c.is_whitespace()
}

/// / で区切る (フォルダ)
pub fn slash(c: char) -> bool {
    c == '/'
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(s: &str) -> TextField {
        let mut f = TextField::default();
        f.set(s);
        f
    }

    #[test]
    fn move_and_insert() {
        let mut f = typed("猫ab");
        f.key(KeyCode::Left, KeyModifiers::NONE, space);
        f.key(KeyCode::Left, KeyModifiers::NONE, space);
        f.key(KeyCode::Char('X'), KeyModifiers::NONE, space);
        assert_eq!(f.as_str(), "猫Xab");
        f.key(KeyCode::Home, KeyModifiers::NONE, space);
        f.key(KeyCode::Delete, KeyModifiers::NONE, space);
        assert_eq!(f.as_str(), "Xab");
        f.key(KeyCode::Right, KeyModifiers::NONE, space);
        f.key(KeyCode::Char('k'), KeyModifiers::CONTROL, space);
        assert_eq!(f.as_str(), "X");
    }

    #[test]
    fn words() {
        let mut f = typed("lofi hip hop");
        f.key(KeyCode::Left, KeyModifiers::CONTROL, space);
        f.key(KeyCode::Char('w'), KeyModifiers::CONTROL, space);
        assert_eq!(f.as_str(), "lofi hop");
        let mut d = typed("~/Music/new/");
        d.key(KeyCode::Char('w'), KeyModifiers::CONTROL, slash);
        assert_eq!(d.as_str(), "~/Music/");
    }

    #[test]
    fn scroll() {
        let mut f = typed("abcdefghij");
        assert_eq!(f.view(5), ("ghij", 4));
        f.key(KeyCode::Home, KeyModifiers::NONE, space);
        assert_eq!(f.view(5), ("abcde", 0));
        assert_eq!(typed("あいう").view(10), ("あいう", 6));
    }
}
