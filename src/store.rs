//! SQLite history / bookmarks / downloads storage (blueprint §7.3).

use rusqlite::{params, Connection};

#[derive(Debug, Clone)]
pub struct HistoryEntry {
    pub url: String,
    pub title: String,
    pub visit_count: i64,
    pub last_visited: i64,
}

#[derive(Debug, Clone)]
pub struct Bookmark {
    pub url: String,
    pub title: String,
    pub added_at: i64,
}

#[derive(Debug, Clone)]
pub struct DownloadRecord {
    pub url: String,
    pub filename: String,
    pub path: String,
    pub state: String,
    pub started_at: i64,
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: &std::path::Path) -> rusqlite::Result<Self> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS history (
                url TEXT PRIMARY KEY,
                title TEXT NOT NULL DEFAULT '',
                visit_count INTEGER NOT NULL DEFAULT 0,
                last_visited INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS bookmarks (
                url TEXT PRIMARY KEY,
                title TEXT NOT NULL DEFAULT '',
                added_at INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS downloads (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                url TEXT NOT NULL,
                filename TEXT NOT NULL DEFAULT '',
                path TEXT NOT NULL DEFAULT '',
                state TEXT NOT NULL DEFAULT 'started',
                started_at INTEGER NOT NULL DEFAULT 0
            );",
        )?;
        Ok(Self { conn })
    }

    pub fn in_memory() -> rusqlite::Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE TABLE history (url TEXT PRIMARY KEY, title TEXT NOT NULL DEFAULT '', visit_count INTEGER NOT NULL DEFAULT 0, last_visited INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE bookmarks (url TEXT PRIMARY KEY, title TEXT NOT NULL DEFAULT '', added_at INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE downloads (id INTEGER PRIMARY KEY AUTOINCREMENT, url TEXT NOT NULL, filename TEXT NOT NULL DEFAULT '', path TEXT NOT NULL DEFAULT '', state TEXT NOT NULL DEFAULT 'started', started_at INTEGER NOT NULL DEFAULT 0);",
        )?;
        Ok(Self { conn })
    }

    pub fn record_visit(&self, url: &str, title: &str) {
        if url.starts_with("about:") || url.starts_with("data:") || url.is_empty() {
            return;
        }
        let _ = self.conn.execute(
            "INSERT INTO history (url, title, visit_count, last_visited)
             VALUES (?1, ?2, 1, ?3)
             ON CONFLICT(url) DO UPDATE SET
                title = CASE WHEN excluded.title <> '' THEN excluded.title ELSE history.title END,
                visit_count = history.visit_count + 1,
                last_visited = excluded.last_visited",
            params![url, title, now_secs()],
        );
    }

    pub fn recent_history(&self, limit: usize) -> Vec<HistoryEntry> {
        let mut stmt = match self.conn.prepare(
            "SELECT url, title, visit_count, last_visited FROM history ORDER BY last_visited DESC LIMIT ?1",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let rows = stmt.query_map(params![limit as i64], |r| {
            Ok(HistoryEntry {
                url: r.get(0)?,
                title: r.get(1)?,
                visit_count: r.get(2)?,
                last_visited: r.get(3)?,
            })
        });
        match rows {
            Ok(rows) => rows.filter_map(|r| r.ok()).collect(),
            Err(_) => Vec::new(),
        }
    }

    pub fn search_history(&self, query: &str, limit: usize) -> Vec<HistoryEntry> {
        if query.trim().is_empty() {
            return self.recent_history(limit);
        }
        let pat = format!("%{}%", query.trim());
        let mut stmt = match self.conn.prepare(
            "SELECT url, title, visit_count, last_visited FROM history WHERE url LIKE ?1 OR title LIKE ?1 ORDER BY last_visited DESC LIMIT ?2",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let rows = stmt.query_map(params![pat, limit as i64], |r| {
            Ok(HistoryEntry {
                url: r.get(0)?,
                title: r.get(1)?,
                visit_count: r.get(2)?,
                last_visited: r.get(3)?,
            })
        });
        match rows {
            Ok(rows) => rows.filter_map(|r| r.ok()).collect(),
            Err(_) => Vec::new(),
        }
    }

    pub fn clear_history(&self) {
        let _ = self.conn.execute("DELETE FROM history", []);
    }

    pub fn is_bookmarked(&self, url: &str) -> bool {
        self.conn
            .query_row("SELECT COUNT(*) FROM bookmarks WHERE url = ?1", params![url], |r| {
                r.get::<_, i64>(0)
            })
            .map(|c| c > 0)
            .unwrap_or(false)
    }

    /// Toggle bookmark; returns the new state (true = now bookmarked).
    pub fn toggle_bookmark(&self, url: &str, title: &str) -> bool {
        if self.is_bookmarked(url) {
            let _ = self.conn.execute("DELETE FROM bookmarks WHERE url = ?1", params![url]);
            false
        } else {
            let _ = self.conn.execute(
                "INSERT OR IGNORE INTO bookmarks (url, title, added_at) VALUES (?1, ?2, ?3)",
                params![url, title, now_secs()],
            );
            true
        }
    }

    pub fn bookmarks(&self) -> Vec<Bookmark> {
        let mut stmt = match self.conn.prepare(
            "SELECT url, title, added_at FROM bookmarks ORDER BY added_at DESC",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let rows = stmt.query_map([], |r| {
            Ok(Bookmark {
                url: r.get(0)?,
                title: r.get(1)?,
                added_at: r.get(2)?,
            })
        });
        match rows {
            Ok(rows) => rows.filter_map(|r| r.ok()).collect(),
            Err(_) => Vec::new(),
        }
    }

    pub fn remove_bookmark(&self, url: &str) {
        let _ = self.conn.execute("DELETE FROM bookmarks WHERE url = ?1", params![url]);
    }

    pub fn record_download(&self, url: &str, filename: &str, path: &str, state: &str) -> i64 {
        let _ = self.conn.execute(
            "INSERT INTO downloads (url, filename, path, state, started_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![url, filename, path, state, now_secs()],
        );
        self.conn.last_insert_rowid()
    }

    pub fn update_download_state(&self, id: i64, state: &str, path: &str) {
        let _ = self.conn.execute(
            "UPDATE downloads SET state = ?1, path = CASE WHEN ?2 <> '' THEN ?2 ELSE path END WHERE id = ?3",
            params![state, path, id],
        );
    }

    pub fn downloads(&self) -> Vec<DownloadRecord> {
        let mut stmt = match self.conn.prepare(
            "SELECT url, filename, path, state, started_at FROM downloads ORDER BY started_at DESC LIMIT 100",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let rows = stmt.query_map([], |r| {
            Ok(DownloadRecord {
                url: r.get(0)?,
                filename: r.get(1)?,
                path: r.get(2)?,
                state: r.get(3)?,
                started_at: r.get(4)?,
            })
        });
        match rows {
            Ok(rows) => rows.filter_map(|r| r.ok()).collect(),
            Err(_) => Vec::new(),
        }
    }

    /// Netscape bookmark-file export (importable by Firefox/Chromium).
    pub fn export_bookmarks_html(&self) -> String {
        let mut out = String::from(
            "<!DOCTYPE NETSCAPE-Bookmark-file-1>\n<!-- This is an automatically generated file.\n     It will be read in as a bookmark file.\n     Exported by Nugget Browser. -->\n<META HTTP-EQUIV=\"Content-Type\" CONTENT=\"text/html; charset=UTF-8\">\n<TITLE>Bookmarks</TITLE>\n<H1>Bookmarks</H1>\n<DL><p>\n",
        );
        for b in self.bookmarks() {
            out.push_str(&format!(
                "    <DT><A HREF=\"{}\" ADD_DATE=\"{}\">{}</A>\n",
                escape_html_attr(&b.url),
                b.added_at,
                escape_html_text(if b.title.is_empty() { &b.url } else { &b.title })
            ));
        }
        out.push_str("</DL><p>\n");
        out
    }
}

pub fn escape_html_attr(s: &str) -> String {
    s.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;")
}
pub fn escape_html_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_bookmarks_roundtrip() {
        let s = Store::in_memory().unwrap();
        s.record_visit("https://example.com/", "Example");
        s.record_visit("https://example.com/", "Example");
        let h = s.recent_history(10);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].visit_count, 2);
        assert!(s.search_history("exa", 10).len() == 1);
        assert!(s.toggle_bookmark("https://example.com/", "Example"));
        assert!(s.is_bookmarked("https://example.com/"));
        assert!(!s.toggle_bookmark("https://example.com/", "Example"));
        s.clear_history();
        assert!(s.recent_history(10).is_empty());
    }

    #[test]
    fn export_html_escapes() {
        let s = Store::in_memory().unwrap();
        s.toggle_bookmark("https://example.com/?a=1&b=2", "A <B>");
        let html = s.export_bookmarks_html();
        assert!(html.contains("a=1&amp;b=2"), "{html}");
        assert!(html.contains("A &lt;B&gt;"), "{html}");
    }
}
