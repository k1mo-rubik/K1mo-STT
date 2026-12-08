use rusqlite::{Connection, Result, TransactionBehavior, params};
use std::path::Path;

pub const PAGE_SIZE: u64 = 20;
pub const WORDS_PER_LEVEL: u64 = 250;

pub struct Entry {
    pub id: i64,
    pub time: String,
    pub file: Option<String>,
    pub text: String,
    pub audio_ms: u64,
    pub words: u64,
    pub favorite: bool,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Filter {
    pub query: String,
    pub favorites: bool,
}

#[derive(Default)]
pub struct Stats {
    pub dictations: u64,
    pub words: u64,
    pub audio_ms: u64,
    pub saved_ms: u64,
}

#[derive(Default)]
pub struct Page {
    pub entries: Vec<Entry>,
    pub number: u64,
    pub total: u64,
    pub stats: Stats,
    pub filter: Filter,
}

pub struct History(Connection);

impl History {
    pub fn open(path: &Path) -> Result<Self> {
        let mut db = Connection::open(path)?;
        db.execute_batch("PRAGMA secure_delete = ON")?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS entries (
                 id INTEGER PRIMARY KEY AUTOINCREMENT, created INTEGER NOT NULL,
                 file TEXT, body TEXT NOT NULL, words INTEGER NOT NULL, audio_ms INTEGER NOT NULL,
                 favorite INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS totals (
                 id INTEGER PRIMARY KEY CHECK (id = 1), dictations INTEGER NOT NULL,
                 words INTEGER NOT NULL, audio_ms INTEGER NOT NULL, saved_ms INTEGER NOT NULL
             );
             INSERT OR IGNORE INTO totals VALUES (1, 0, 0, 0, 0);",
        )?;
        let has_favorite: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('entries') WHERE name='favorite')",
            [],
            |r| r.get(0),
        )?;
        if !has_favorite {
            tx.execute_batch("ALTER TABLE entries ADD COLUMN favorite INTEGER NOT NULL DEFAULT 0")?;
        }
        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS entry_favorites ON entries(id) WHERE favorite=1",
        )?;
        let indexed: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='entry_search' AND type='table')",
            [],
            |r| r.get(0),
        )?;
        if !indexed {
            tx.execute_batch(
                "CREATE VIRTUAL TABLE entry_search USING fts5(body, file, content='entries', content_rowid='id');
                 INSERT INTO entry_search(entry_search, rank) VALUES('secure-delete', 1);
                 INSERT INTO entry_search(entry_search) VALUES('rebuild');
                 CREATE TRIGGER entry_search_insert AFTER INSERT ON entries BEGIN
                     INSERT INTO entry_search(rowid, body, file) VALUES(new.id, new.body, new.file);
                 END;
                 CREATE TRIGGER entry_search_delete AFTER DELETE ON entries BEGIN
                     INSERT INTO entry_search(entry_search,rowid,body,file) VALUES('delete',old.id,old.body,old.file);
                 END;"
            )?;
        }
        tx.commit()?;
        Ok(Self(db))
    }

    pub fn record(&mut self, text: &str, audio_ms: u64, file: Option<&str>) -> Result<i64> {
        let words = text
            .split_whitespace()
            .filter(|w| w.chars().any(char::is_alphanumeric))
            .count() as u64;
        let tx = self.0.transaction()?;
        tx.execute(
            "INSERT INTO entries (created, file, body, words, audio_ms) VALUES (unixepoch(), ?1, ?2, ?3, ?4)",
            params![file, text, words, audio_ms],
        )?;
        let id = tx.last_insert_rowid();
        if file.is_none() {
            // Typing baseline: 40 words per minute, or 1,500 ms per word.
            let saved_ms = (words * 1500).saturating_sub(audio_ms);
            tx.execute(
                "UPDATE totals SET dictations=dictations+1, words=words+?1,
                                  audio_ms=audio_ms+?2, saved_ms=saved_ms+?3 WHERE id=1",
                params![words, audio_ms, saved_ms],
            )?;
        }
        tx.commit()?;
        Ok(id)
    }

    pub fn remove(&self, id: i64) -> Result<()> {
        self.0.execute("DELETE FROM entries WHERE id=?1", [id])?;
        Ok(())
    }

    pub fn text(&self, id: i64) -> Result<String> {
        self.0
            .query_row("SELECT body FROM entries WHERE id=?1", [id], |r| r.get(0))
    }

    pub fn set_favorite(&self, id: i64, favorite: bool) -> Result<()> {
        if self.0.execute(
            "UPDATE entries SET favorite=?1 WHERE id=?2",
            params![favorite, id],
        )? == 0
        {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        Ok(())
    }

    pub fn page(&mut self, requested: u64, filter: &Filter) -> Result<Page> {
        // Treat each entered word as a literal prefix, including FTS operators
        // such as AND. Unicode-aware tokenization also handles Russian case.
        let query = filter.query.trim();
        let search = query
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(|word| format!("\"{word}\"*"))
            .collect::<Vec<_>>()
            .join(" AND ");
        let (mut condition, pattern) = if query.is_empty() {
            ("?1=''".to_owned(), "")
        } else if search.is_empty() {
            ("(instr(body, ?1)>0 OR instr(file, ?1)>0)".to_owned(), query)
        } else {
            (
                "id IN (SELECT rowid FROM entry_search WHERE entry_search MATCH ?1)".to_owned(),
                search.as_str(),
            )
        };
        if filter.favorites {
            condition.push_str(" AND favorite=1");
        }
        let tx = self.0.transaction()?;
        let total: u64 = tx.query_row(
            &format!("SELECT COUNT(*) FROM entries WHERE {condition}"),
            [pattern],
            |r| r.get(0),
        )?;
        let number = requested.min(total.saturating_sub(1) / PAGE_SIZE);
        let stats = tx.query_row(
            "SELECT dictations, words, audio_ms, saved_ms FROM totals WHERE id=1",
            [],
            |r| {
                Ok(Stats {
                    dictations: r.get(0)?,
                    words: r.get(1)?,
                    audio_ms: r.get(2)?,
                    saved_ms: r.get(3)?,
                })
            },
        )?;
        let select = format!(
            "SELECT id, strftime('%d.%m.%Y %H:%M',created,'unixepoch','localtime'), file, body, words, audio_ms, favorite
             FROM entries WHERE {condition} ORDER BY id DESC LIMIT ?2 OFFSET ?3",
        );
        let entries = tx
            .prepare(&select)?
            .query_map(params![pattern, PAGE_SIZE, number * PAGE_SIZE], |r| {
                Ok(Entry {
                    id: r.get(0)?,
                    time: r.get(1)?,
                    file: r.get(2)?,
                    text: r.get(3)?,
                    words: r.get(4)?,
                    audio_ms: r.get(5)?,
                    favorite: r.get(6)?,
                })
            })?
            .collect::<Result<Vec<_>>>()?;
        tx.commit()?;
        Ok(Page {
            entries,
            number,
            total,
            stats,
            filter: filter.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_database_becomes_searchable_and_favorites_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.sqlite");
        let old = Connection::open(&path).unwrap();
        old.execute_batch(
            "CREATE TABLE entries(id INTEGER PRIMARY KEY AUTOINCREMENT, created INTEGER NOT NULL,
                                 file TEXT, body TEXT NOT NULL, words INTEGER NOT NULL, audio_ms INTEGER NOT NULL);
             CREATE TABLE totals(id INTEGER PRIMARY KEY, dictations INTEGER, words INTEGER, audio_ms INTEGER, saved_ms INTEGER);
             INSERT INTO totals VALUES(1, 8, 70, 45000, 60000);
             INSERT INTO entries VALUES(17,1000,'План встречи.wav','Договор подписан утром.',3,0);"
        ).unwrap();
        drop(old);
        let mut db = History::open(&path).unwrap();
        let mut filter = Filter {
            query: "УТР плАН дог".into(),
            favorites: false,
        };
        let page = db.page(0, &filter).unwrap();
        assert_eq!(page.entries[0].id, 17);
        assert!(!page.entries[0].favorite);
        assert_eq!(page.stats.words, 70);
        assert_eq!(db.text(17).unwrap(), "Договор подписан утром.");
        db.set_favorite(17, true).unwrap();
        drop(db);
        let mut db = History::open(&path).unwrap();
        filter.favorites = true;
        let page = db.page(0, &filter).unwrap();
        assert_eq!(page.total, 1);
        assert!(page.entries[0].favorite);
        db.set_favorite(17, false).unwrap();
        assert_eq!(db.page(0, &filter).unwrap().total, 0);
        db.remove(17).unwrap();
        filter.favorites = false;
        assert_eq!(db.page(0, &filter).unwrap().total, 0);
        assert!(db.text(17).is_err());
        assert!(db.set_favorite(17, true).is_err());
    }

    #[test]
    fn search_and_favorites_apply_before_paging_and_preserve_global_stats() {
        let mut db = History::open(Path::new(":memory:")).unwrap();
        let oldest = db.record("важный план AND задача 🦀", 100, None).unwrap();
        db.set_favorite(oldest, true).unwrap();
        for i in 0..PAGE_SIZE + 2 {
            db.record(&format!("задача на неделю {i}"), 50, None)
                .unwrap();
        }
        let mut filter = Filter {
            query: "ЗАДА".into(),
            favorites: false,
        };
        let page = db.page(1, &filter).unwrap();
        assert_eq!(page.number, 1);
        assert_eq!(page.entries.last().unwrap().id, oldest);
        filter.favorites = true;
        let page = db.page(1, &filter).unwrap();
        assert_eq!(page.number, 0);
        assert_eq!(page.total, 1);
        assert_eq!(page.stats.dictations, PAGE_SIZE + 3);
        for literal in ["and важ", "🦀", "зада + \"AND\""] {
            filter.query = literal.into();
            assert_eq!(db.page(0, &filter).unwrap().entries[0].id, oldest);
        }
        filter.query = "план неттакогослова".into();
        assert_eq!(db.page(0, &filter).unwrap().total, 0);
    }

    #[test]
    fn delete_one_message_preserves_other_text_and_lifetime_stats_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite");
        let mut db = History::open(&path).unwrap();
        let id = db.record("Раз два три!", 2000, None).unwrap();
        db.record("долго", 5000, None).unwrap();
        db.record("Текст файла", 0, Some("test.wav")).unwrap();
        db.remove(id).unwrap();
        drop(db);
        let page = History::open(&path)
            .unwrap()
            .page(9, &Filter::default())
            .unwrap();
        assert_eq!(page.total, 2);
        assert_eq!(page.number, 0);
        assert_eq!(page.entries[1].text, "долго");
        assert_eq!(page.stats.words, 4);
        assert_eq!(page.stats.dictations, 2);
        assert_eq!(page.stats.audio_ms, 7000);
        assert_eq!(page.stats.saved_ms, 2500);
    }
}
