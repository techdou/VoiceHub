use rusqlite::{params, Connection, Result as SqlResult};
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

/// 新库的种子值。JSON 字面量用不了常量，快捷键几项与 crate::defaults 的对账在 defaults.rs 的测试里。
pub(crate) const DEFAULT_SETTINGS: &[(&str, &str)] = &[
    // 两个快捷键默认值按平台不同（mac 没有右 Ctrl），字面量来自 defaults.rs 的宏。
    ("shortcutPTT", concat!("\"", crate::default_shortcut_ptt!(), "\"")),
    // VoiceHub：嵌入运行时默认本地模式、AI 整理默认关（宿主工作区按需开启）。
    ("workMode", r#""local""#),
    ("aiEnabled", "false"),
    ("shortcutPTTCombo", r#""Alt+Q""#),
    ("shortcutHandsFree", concat!("\"", crate::default_shortcut_hands_free!(), "\"")),
    ("shortcutToggleAi", r#""""#),
    ("autoLaunch", "true"),
    ("selectedMic", r#""""#),
    ("hotwords", "[]"),
    ("builtinHotwordSets", r#"{"ai":false}"#),
    ("stats", r#"{"totalDurationSec":0,"totalChars":0}"#),
    ("activePresetId", r#""intent""#),
];

/// Collection keys that map to dedicated tables instead of app_settings
const COLLECTION_KEYS: &[&str] = &[
    "history",
    "manualCorrections",
    "feedbackQueue",
    "promptPresets",
    "appPromptRules",
];

fn is_collection_key(key: &str) -> bool {
    COLLECTION_KEYS.contains(&key)
}

fn collection_table(key: &str) -> Option<&'static str> {
    match key {
        "history" => Some("history_records"),
        "manualCorrections" => Some("manual_corrections"),
        "feedbackQueue" => Some("feedback_queue"),
        "promptPresets" => Some("prompt_presets"),
        "appPromptRules" => Some("app_prompt_rules"),
        _ => None,
    }
}

pub struct Storage {
    pub db: Mutex<Connection>,
    /// false = 内存库：本次运行期间的修改退出后不会留下（见 `open_or_recover`）。
    persistent: bool,
}

/// 库打不开时做了什么，启动后要告诉用户。
#[derive(Debug, Clone)]
pub enum StorageRecovery {
    /// 原库损坏，已改名备份，换了一个新库启动。数据其实还在备份文件里。
    MovedAside { backup: PathBuf, error: String },
    /// 本次用内存库运行，退出后什么都不留。文件现在在哪、提示该怎么写，由 `cause` 决定。
    InMemory { error: String, cause: InMemoryCause },
}

/// 落到内存库的原因。用户最关心的是「我的文件怎么样了」，而这里的每一种答案都不一样，
/// 所以不折叠成「原文件没动」加一个可选的备份路径——回滚也失败时那样说是指错了位置。
#[derive(Debug, Clone)]
pub enum InMemoryCause {
    /// 库只是此刻打不开（被占用、没权限、磁盘满…），并没有坏。没有文件被移动或改名——
    /// 除了一种例外：启动时发现「主库不在、WAL 还在」并把它挪开了（见 `moved_wal`）。
    ///
    /// 只能承诺到「没有文件被移动或改名」：走到这一步之前 `Storage::new` 已经可能写过盘
    /// （建文件、切 WAL、跑迁移），「一个字节都没动」并不成立。
    Unavailable { moved_wal: Option<PathBuf> },
    /// 库损坏，但一个文件都没移走，或者移了又改回原处。没有文件被移动或改名；
    /// 是哪一步失败写在 `error` 里。
    DamagedNotMoved,
    /// 库损坏，主库连同 WAL 已移到 `backup`，但新库没建起来（磁盘满、没权限）。
    FreshDatabaseFailed { backup: PathBuf },
    /// 库损坏。主库已移到恢复目录，WAL 却移不走，把主库改回去也失败了。
    Split { backup: PathBuf, wal: PathBuf },
    /// 原数据保留在恢复目录，无法将该目录归档。下次启动会重试。
    RecoveryNotFinalized { backup: PathBuf },
    /// 主库文件不在了，它的 WAL 还在原位且挪不开。不能在它旁边建新库。
    StrandedWal { wal: PathBuf },
}

/// 打不开的原因决定了能不能动文件。
enum OpenFailure {
    /// 文件内容不是可用的数据库。
    Corrupt,
    /// 此刻用不了：被占用、没权限、只读、磁盘满、I/O 错误……文件本身没有坏。
    Unavailable,
}

/// 只有 SQLite 明确说「这不是数据库 / 数据库已损坏」才算坏。其余一律按「此刻打不开」处理：
/// 判断错的代价不对称——把一个好端端的库当成坏的移走，用户看到的是设置和历史全部消失。
fn classify_open_failure(error: &rusqlite::Error) -> OpenFailure {
    match error {
        rusqlite::Error::SqliteFailure(ffi_error, _)
            if matches!(ffi_error.code, rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase) =>
        {
            OpenFailure::Corrupt
        }
        _ => OpenFailure::Unavailable,
    }
}

#[derive(Debug)]
enum MoveOutcome {
    /// 恢复目录已归档。
    Moved,
    /// 一个文件都没动。
    NotMoved(String),
    /// 主库改过名又改了回去，现在和开始前一样。
    PutBack(String),
    /// 主库在恢复目录，WAL 还在原位，主库无法改回去。
    Split { backup: PathBuf, wal: PathBuf, reason: String },
    /// 一组文件留在恢复目录，等待归档。
    NotFinalized { backup: PathBuf, reason: String },
}

// 仅供测试注入故障。真实文件系统里造不出「主库改回去也失败」：两个改名之间没有能插进来的时机，
// 而被别的句柄占住的主库连第一次改名都过不去。占一位就自动复位，不影响同一个测试里的后续调用。
#[cfg(test)]
thread_local! {
    static FAIL_WAL_RENAME: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FAIL_ROLLBACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn side_path(path: &std::path::Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

fn pending_database(db_path: &std::path::Path) -> PathBuf {
    side_path(db_path, ".recovering").join(db_path.file_name().unwrap_or_else(|| "sayit.db".as_ref()))
}

fn recovery_backup(db_path: &std::path::Path) -> PathBuf {
    let suffix = format!(".corrupt-{}-{}", chrono::Local::now().format("%Y%m%d-%H%M%S"), uuid::Uuid::new_v4());
    side_path(db_path, &suffix).join(db_path.file_name().unwrap_or_else(|| "sayit.db".as_ref()))
}

fn rename_back(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    #[cfg(test)]
    if FAIL_ROLLBACK.with(|flag| flag.replace(false)) {
        return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "injected"));
    }
    fs::rename(from, to)
}

/// 只有改名返回 NotFound 才算没有 WAL。`-shm` 是可重建的索引，尽力移动。
fn move_wal_and_index(db_path: &std::path::Path, target: &std::path::Path) -> std::io::Result<()> {
    let wal = side_path(db_path, "-wal");
    #[cfg(test)]
    let injected = FAIL_WAL_RENAME.with(|flag| flag.replace(false));
    #[cfg(not(test))]
    let injected = false;
    let renamed = if injected {
        Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "injected"))
    } else {
        fs::rename(&wal, side_path(target, "-wal"))
    };
    if let Err(e) = renamed {
        if e.kind() != std::io::ErrorKind::NotFound {
            return Err(e);
        }
    }

    let shm = side_path(db_path, "-shm");
    if fs::rename(&shm, side_path(target, "-shm")).is_err() {
        let _ = fs::remove_file(&shm);
    }
    Ok(())
}

/// 先把主库放进固定的恢复目录。只有这个目录里的主库证明上次移动已开始；整组文件就绪后一次归档。
fn move_aside(db_path: &std::path::Path, backup: &std::path::Path) -> MoveOutcome {
    let pending = pending_database(db_path);
    let pending_dir = pending.parent().unwrap();
    // 上次可能在创建目录后、移动主库前中断。只清理空目录。
    let _ = fs::remove_dir(pending_dir);
    if let Err(e) = fs::create_dir(pending_dir) {
        return MoveOutcome::NotMoved(format!("cannot create the database recovery directory: {e}"));
    }
    if let Err(e) = fs::rename(db_path, &pending) {
        let _ = fs::remove_dir(pending_dir);
        return MoveOutcome::NotMoved(format!("cannot rename the database: {e}"));
    }
    if let Err(e) = move_wal_and_index(db_path, &pending) {
        return match rename_back(&pending, db_path) {
            Ok(()) => {
                let _ = fs::remove_dir(pending_dir);
                MoveOutcome::PutBack(format!("cannot rename its write-ahead log: {e}"))
            }
            Err(rollback) => MoveOutcome::Split {
                reason: format!("cannot rename its write-ahead log: {e}; putting the database back failed too: {rollback}; the database now sits at {}", pending.display()),
                backup: pending,
                wal: side_path(db_path, "-wal"),
            },
        };
    }
    match fs::rename(pending_dir, backup.parent().unwrap()) {
        Ok(()) => MoveOutcome::Moved,
        Err(e) => MoveOutcome::NotFinalized { backup: pending, reason: format!("cannot archive the database recovery directory: {e}") },
    }
}

impl Storage {
    /// 打开本地库；打不开也绝不让应用起不来。
    ///
    /// 原来是 `Storage::new(..).expect(..)`：库文件一坏（断电写到一半、杀毒软件锁住、
    /// 磁盘坏道），每次启动都在窗口创建之前 panic —— 双击没反应、没有窗口也没有提示，
    /// 和 0.1.4 那次运行库问题一模一样，用户只能重装，重装还不删这个库，于是永远起不来。
    ///
    /// 分两种情况：
    /// - **库真的坏了**（不是数据库 / 已损坏）：把原文件连同 WAL 保留在 `sayit.db.corrupt-*`
    ///   目录里，换新库启动。移动只成功一半时不建新库，并告诉用户两半各在哪
    ///   （见 `InMemoryCause::Split`）。
    /// - **只是此刻打不开**（被别的程序占用、没权限、磁盘满）：不移动、不改名任何文件，用内存库启动。
    ///   上游把这种情况也当成损坏去改名——被占用的那一下，用户的设置和历史就被移走了。
    pub fn open_or_recover(db_path: PathBuf) -> (Self, Option<StorageRecovery>) {
        let in_memory = |error: String, cause: InMemoryCause| {
            let storage =
                Self::new(PathBuf::from(":memory:")).expect("an in-memory SQLite database must always open");
            log::error!("[storage] running on an in-memory database; nothing will be saved this session ({error})");
            (storage, Some(StorageRecovery::InMemory { error, cause }))
        };

        let interrupted_backup = match Self::finish_interrupted_move(&db_path) {
            Ok(backup) => backup,
            Err((cause, error)) => return in_memory(error, cause),
        };
        // SQLite 会向新库回放留在原路径的 WAL。即使无法确定归属，也要先独立存放。
        let moved_wal = match Self::set_aside_orphan_wal(&db_path) {
            Ok(wal) => wal,
            Err(wal) => {
                log::error!(
                    "[storage] the database file is missing but its write-ahead log {} cannot be moved away; \
                     refusing to create a database beside it",
                    wal.display()
                );
                return in_memory(
                    "the database file is missing and its write-ahead log could not be moved away".to_string(),
                    InMemoryCause::StrandedWal { wal },
                );
            }
        };

        let first_error = match Self::new(db_path.clone()) {
            Ok(storage) => {
                let recovery = interrupted_backup.map(|backup| StorageRecovery::MovedAside {
                    backup,
                    error: "a move interrupted earlier was completed".into(),
                });
                return (storage, recovery);
            }
            Err(error) => error,
        };
        let error = first_error.to_string();
        log::error!("[storage] failed to open {}: {}", db_path.display(), error);
        if let Some(backup) = interrupted_backup {
            return in_memory(error, InMemoryCause::FreshDatabaseFailed { backup });
        }

        if let OpenFailure::Unavailable = classify_open_failure(&first_error) {
            log::error!(
                "[storage] the database is not readable right now but is not reported as damaged; \
                 no file is moved or renamed{}",
                if moved_wal.is_some() { " (the stranded write-ahead log was set aside first)" } else { "" }
            );
            return in_memory(error, InMemoryCause::Unavailable { moved_wal });
        }

        let backup = recovery_backup(&db_path);
        match move_aside(&db_path, &backup) {
            MoveOutcome::Moved => {}
            MoveOutcome::NotMoved(reason) | MoveOutcome::PutBack(reason) => {
                log::error!("[storage] the damaged database could not be moved aside ({reason}); no file is away from its place");
                return in_memory(format!("{error}; {reason}"), InMemoryCause::DamagedNotMoved);
            }
            MoveOutcome::Split { backup, wal, reason } => {
                log::error!("[storage] the damaged database and its write-ahead log are now in two places: {} / {}", backup.display(), wal.display());
                return in_memory(format!("{error}; {reason}"), InMemoryCause::Split { backup, wal });
            }
            MoveOutcome::NotFinalized { backup, reason } => {
                return in_memory(format!("{error}; {reason}"), InMemoryCause::RecoveryNotFinalized { backup });
            }
        }
        match Self::new(db_path.clone()) {
            Ok(storage) => {
                log::warn!("[storage] started with a fresh database; the old one was kept at {}", backup.display());
                (storage, Some(StorageRecovery::MovedAside { backup, error }))
            }
            Err(second_error) => {
                log::error!("[storage] fresh database also failed: {}", second_error);
                in_memory(
                    format!("{error}; the fresh database failed too: {second_error}"),
                    InMemoryCause::FreshDatabaseFailed { backup },
                )
            }
        }
    }

    fn finish_interrupted_move(db_path: &std::path::Path) -> Result<Option<PathBuf>, (InMemoryCause, String)> {
        if !matches!(db_path.try_exists(), Ok(false)) {
            return Ok(None);
        }
        let pending = pending_database(db_path);
        let archive_error = |e: std::io::Error| (
            InMemoryCause::RecoveryNotFinalized { backup: pending.clone() },
            e.to_string(),
        );
        if !pending.try_exists().map_err(&archive_error)? {
            return Ok(None);
        }
        // 已移入的 WAL 属于这份主库，重试归档时不能覆盖它。
        if !side_path(&pending, "-wal").try_exists().map_err(&archive_error)? {
            move_wal_and_index(db_path, &pending).map_err(|e| (
                InMemoryCause::Split { backup: pending.clone(), wal: side_path(db_path, "-wal") },
                format!("cannot move the interrupted recovery's write-ahead log: {e}"),
            ))?;
        }
        let backup = recovery_backup(db_path);
        fs::rename(pending.parent().unwrap(), backup.parent().unwrap()).map_err(archive_error)?;
        Ok(Some(backup))
    }

    /// 主库和恢复记录都不在原处时，孤立 WAL 独立保留，不从历史备份猜它的归属。
    fn set_aside_orphan_wal(db_path: &std::path::Path) -> Result<Option<PathBuf>, PathBuf> {
        match db_path.try_exists() {
            Ok(false) => {}
            // 主库还在原位就没事可做。打探出错也按「还在」处理：宁可不去碰它旁边的文件。
            _ => return Ok(None),
        }
        let wal = side_path(db_path, "-wal");
        let target = side_path(&wal, &format!(".orphan-{}", uuid::Uuid::new_v4()));
        match fs::rename(&wal, &target) {
            Ok(()) => {}
            // 确实没有 WAL：主库只是单纯不在（第一次启动，或被整个删掉）。
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                log::error!("[storage] cannot move the orphaned write-ahead log {} aside: {e}", wal.display());
                return Err(wal);
            }
        }
        // 索引只是 WAL 的派生物，跟着挪最好；挪不动就算了。
        let _ = fs::rename(side_path(db_path, "-shm"), side_path(&target, "-shm"));
        log::warn!("[storage] the database file was missing while its write-ahead log was still in place; the log was kept at {}", target.display());
        Ok(Some(target))
    }

    /// 拿连接。锁被某次 panic「污染」时照样拿：SQLite 连接本身没坏，
    /// 原来的 `lock().unwrap()` 会让一次意外 panic 之后的每次读写都跟着 panic。
    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn new(db_path: PathBuf) -> SqlResult<Self> {
        let persistent = db_path.as_os_str() != ":memory:";
        if db_path.as_os_str() != ":memory:" {
            if let Some(parent) = db_path.parent() {
                let _ = fs::create_dir_all(parent);
            }
        }

        let conn = Connection::open(&db_path)?;
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;")?;

        let storage = Self { db: Mutex::new(conn), persistent };
        storage.apply_migrations()?;
        storage.seed_defaults()?;
        Ok(storage)
    }

    /// 本次运行的修改会不会留下来。内存库（见 `open_or_recover`）不会。
    pub fn is_persistent(&self) -> bool {
        self.persistent
    }

    /// 「导入 / 恢复」在动任何文件之前先过这一关。
    ///
    /// 内存库上这类操作只会假装成功：数据写进内存，界面报告完成并自动重启，然后什么都没留下。
    /// 与其让用户经历一次「导入成功 → 重启 → 数据没了」，不如一开始就说清楚原因。
    pub fn require_persistent(&self) -> Result<(), String> {
        if self.is_persistent() {
            return Ok(());
        }
        Err(
            "Settings and history are not being saved in this session because the local data file \
             could not be opened, so an import would be lost on restart. Free disk space or fix \
             write permission for the data directory, restart, then import again."
                .into(),
        )
    }

    /// 每个迁移的改表语句和它的版本登记在同一个事务里提交。
    ///
    /// 原来两步各自提交：进程在中间被打断，或者改表之后登记失败，就留下一份「列已经加上了、
    /// 版本却没登记」的库。下次启动重跑 `ALTER TABLE`，报「列重复」——那不是页损坏，按
    /// 「此刻打不开」处理，于是每次启动都是临时空库，而它自己永远不会好。
    fn apply_migrations(&self) -> SqlResult<()> {
        let mut db = self.conn();
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
                version INTEGER PRIMARY KEY,
                name TEXT NOT NULL,
                applied_at INTEGER NOT NULL
            )"
        )?;
        let tx = db.transaction()?;

        // Migration 1: init
        if !Self::migration_exists(&tx, 1)? {
            tx.execute_batch(include_str!("migration_001.sql"))?;
            Self::record_migration(&tx, 1, "init-sqlite-storage")?;
        }

        // Migration 2: add audio_file_path
        if !Self::migration_exists(&tx, 2)? {
            // 旧版留下的半截现场：列在，只补登记。
            if !Self::column_exists(&tx, "history_records", "audio_file_path")? {
                tx.execute_batch("ALTER TABLE history_records ADD COLUMN audio_file_path TEXT;")?;
            }
            Self::record_migration(&tx, 2, "add-audio-file-path")?;
        }

        tx.commit()
    }

    fn record_migration(db: &Connection, version: i64, name: &str) -> SqlResult<()> {
        db.execute(
            "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, ?3)",
            params![version, name, chrono::Utc::now().timestamp_millis()],
        )?;
        Ok(())
    }

    fn column_exists(db: &Connection, table: &str, column: &str) -> SqlResult<bool> {
        let mut stmt = db.prepare(&format!("PRAGMA table_info({table})"))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            if row.get::<_, String>(1)? == column {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn migration_exists(db: &Connection, version: i64) -> SqlResult<bool> {
        let count: i64 = db.query_row(
            "SELECT COUNT(*) FROM schema_migrations WHERE version = ?1",
            params![version],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    fn seed_defaults(&self) -> SqlResult<()> {
        let db = self.conn();
        let now = chrono::Utc::now().timestamp_millis();

        for &(key, value_json) in DEFAULT_SETTINGS {
            let exists: bool = db.query_row(
                "SELECT COUNT(*) > 0 FROM app_settings WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )?;
            if !exists {
                db.execute(
                    "INSERT INTO app_settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)",
                    params![key, value_json, now],
                )?;
            }
        }
        Ok(())
    }

    // ─── Get / Set / Delete ───

    pub fn get(&self, key: &str, fallback: Option<&Value>) -> Value {
        if is_collection_key(key) {
            return self.read_collection(key).unwrap_or(Value::Array(vec![]));
        }

        let db = self.conn();
        let result: Option<String> = db
            .query_row(
                "SELECT value_json FROM app_settings WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .ok();

        match result {
            Some(json_str) => serde_json::from_str(&json_str).unwrap_or_else(|_| {
                fallback.cloned().unwrap_or(Value::Null)
            }),
            None => {
                // Check defaults
                for &(k, v) in DEFAULT_SETTINGS {
                    if k == key {
                        return serde_json::from_str(v).unwrap_or(Value::Null);
                    }
                }
                fallback.cloned().unwrap_or(Value::Null)
            }
        }
    }

    /// VoiceHub：自定义 GGUF 模型被引擎接受后，把选择原子提交进设置
    /// （customModelPath + modelId 一致落库，读侧两键永不错位）。
    pub fn select_custom_model(&self, path: &str, model_id: &str) -> SqlResult<()> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        for (key, value) in [("localAsr.customModelPath", path), ("localAsr.modelId", model_id)] {
            tx.execute(
                "INSERT INTO app_settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
                params![key, serde_json::json!(value).to_string(), chrono::Utc::now().timestamp_millis()],
            )?;
        }
        tx.commit()
    }

    pub fn set(&self, key: &str, value: &Value) -> SqlResult<()> {
        if is_collection_key(key) {
            let items = match value {
                Value::Array(arr) => arr.clone(),
                _ => vec![],
            };
            return self.replace_collection(key, &items);
        }

        let db = self.conn();
        let json_str = serde_json::to_string(value).unwrap_or_else(|_| "null".to_string());
        let now = chrono::Utc::now().timestamp_millis();

        db.execute(
            "INSERT INTO app_settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
            params![key, json_str, now],
        )?;
        Ok(())
    }

    pub fn delete(&self, key: &str) -> SqlResult<()> {
        let db = self.conn();
        if let Some(table) = collection_table(key) {
            db.execute(&format!("DELETE FROM {}", table), [])?;
        } else {
            db.execute("DELETE FROM app_settings WHERE key = ?1", params![key])?;
        }
        Ok(())
    }

    // ─── History ───

    pub fn history_list(&self, keyword: Option<&str>, favorite_only: bool, limit: Option<i64>, offset: Option<i64>) -> Vec<Value> {
        let db = self.conn();
        let mut where_clauses = Vec::new();
        let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

        if favorite_only {
            where_clauses.push("favorite = 1".to_string());
        }
        if let Some(kw) = keyword {
            let trimmed = kw.trim().to_lowercase();
            if !trimmed.is_empty() {
                where_clauses.push(format!("LOWER(raw_json) LIKE ?{}", param_values.len() + 1));
                param_values.push(Box::new(format!("%{}%", trimmed)));
            }
        }

        let where_sql = if where_clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", where_clauses.join(" AND "))
        };

        let limit_sql = match limit {
            Some(l) if l > 0 => {
                let off = offset.unwrap_or(0).max(0);
                format!(" LIMIT {} OFFSET {}", l, off)
            }
            _ => String::new(),
        };

        let sql = format!(
            "SELECT raw_json FROM history_records {} ORDER BY list_order ASC{}",
            where_sql, limit_sql
        );

        let params_ref: Vec<&dyn rusqlite::types::ToSql> = param_values.iter().map(|p| p.as_ref()).collect();
        let mut stmt = db.prepare(&sql).unwrap();
        let rows = stmt
            .query_map(params_ref.as_slice(), |row| {
                let json_str: String = row.get(0)?;
                Ok(json_str)
            })
            .unwrap();

        rows.filter_map(|r| r.ok())
            .filter_map(|s| serde_json::from_str(&s).ok())
            .collect()
    }

    pub fn history_count(&self, keyword: Option<&str>, favorite_only: bool) -> i64 {
        let db = self.conn();
        let mut where_clauses = Vec::new();
        let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

        if favorite_only {
            where_clauses.push("favorite = 1".to_string());
        }
        if let Some(kw) = keyword {
            let trimmed = kw.trim().to_lowercase();
            if !trimmed.is_empty() {
                where_clauses.push(format!("LOWER(raw_json) LIKE ?{}", param_values.len() + 1));
                param_values.push(Box::new(format!("%{}%", trimmed)));
            }
        }

        let where_sql = if where_clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", where_clauses.join(" AND "))
        };

        let sql = format!("SELECT COUNT(*) FROM history_records {}", where_sql);
        let params_ref: Vec<&dyn rusqlite::types::ToSql> = param_values.iter().map(|p| p.as_ref()).collect();

        db.query_row(&sql, params_ref.as_slice(), |row| row.get(0)).unwrap_or(0)
    }

    /// 新记录排在最前面。
    ///
    /// list_order 只用来排序（ORDER BY list_order ASC），不要求从 0 开始连续，所以新记录
    /// 取「当前最小值 - 1」即可，走索引。原来是先把全表每行 +1 再插 0，记录越多每次口述
    /// 保存越慢（几千条时每次都是几千行的写入）。插入和统计放进同一个事务，不再三次各自提交。
    pub fn history_add(&self, record: &Value) -> SqlResult<()> {
        let mut db = self.conn();
        let tx = db.transaction()?;

        let list_order: i64 = tx.query_row(
            "SELECT COALESCE(MIN(list_order), 0) - 1 FROM history_records",
            [],
            |row| row.get(0),
        )?;

        let obj = record.as_object().cloned().unwrap_or_default();
        let id = obj.get("id").and_then(|v| v.as_str()).unwrap_or("unknown");
        let timestamp = obj.get("timestamp").and_then(|v| v.as_i64()).unwrap_or(0);
        let favorite = obj.get("favorite").and_then(|v| v.as_bool()).unwrap_or(false);
        let char_count = obj.get("charCount").and_then(|v| v.as_i64()).unwrap_or(0);
        let duration_sec = obj.get("durationSec").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let is_empty = obj.get("isEmpty").and_then(|v| v.as_bool()).unwrap_or(false);
        let app_id = obj.get("appId").and_then(|v| v.as_str());
        let app_name = obj.get("appName").and_then(|v| v.as_str());
        let audio_file_path = obj.get("audioFilePath").and_then(|v| v.as_str());
        let raw_json = serde_json::to_string(record).unwrap_or_else(|_| "{}".to_string());

        tx.execute(
            "INSERT INTO history_records (id, list_order, timestamp, favorite, char_count, duration_sec, is_empty, app_id, app_name, audio_file_path, raw_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![id, list_order, timestamp, favorite as i32, char_count, duration_sec, is_empty as i32, app_id, app_name, audio_file_path, raw_json],
        )?;

        // Update stats
        self.update_stats_delta(&tx, char_count, duration_sec, 1);
        tx.commit()
    }

    pub fn history_update(&self, id: &str, patch: &Value) -> SqlResult<()> {
        let db = self.conn();

        let row: Option<(i64, String)> = db.query_row(
            "SELECT list_order, raw_json FROM history_records WHERE id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).ok();

        let (_list_order, raw_json) = match row {
            Some(r) => r,
            None => return Ok(()),
        };

        let mut prev: serde_json::Map<String, Value> = serde_json::from_str(&raw_json).unwrap_or_default();
        let prev_chars = prev.get("charCount").and_then(|v| v.as_i64()).unwrap_or(0);
        let prev_dur = prev.get("durationSec").and_then(|v| v.as_f64()).unwrap_or(0.0);

        if let Some(patch_obj) = patch.as_object() {
            for (k, v) in patch_obj {
                prev.insert(k.clone(), v.clone());
            }
        }

        let next = Value::Object(prev.clone());
        let timestamp = prev.get("timestamp").and_then(|v| v.as_i64()).unwrap_or(0);
        let favorite = prev.get("favorite").and_then(|v| v.as_bool()).unwrap_or(false);
        let char_count = prev.get("charCount").and_then(|v| v.as_i64()).unwrap_or(0);
        let duration_sec = prev.get("durationSec").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let is_empty = prev.get("isEmpty").and_then(|v| v.as_bool()).unwrap_or(false);
        let app_id = prev.get("appId").and_then(|v| v.as_str()).map(|s| s.to_string());
        let app_name = prev.get("appName").and_then(|v| v.as_str()).map(|s| s.to_string());
        let audio_file_path = prev.get("audioFilePath").and_then(|v| v.as_str()).map(|s| s.to_string());
        let new_json = serde_json::to_string(&next).unwrap_or_else(|_| "{}".to_string());

        db.execute(
            "UPDATE history_records SET timestamp=?1, favorite=?2, char_count=?3, duration_sec=?4, is_empty=?5, app_id=?6, app_name=?7, audio_file_path=?8, raw_json=?9 WHERE id=?10",
            params![timestamp, favorite as i32, char_count, duration_sec, is_empty as i32, app_id, app_name, audio_file_path, new_json, id],
        )?;

        // Update stats: subtract old, add new
        self.update_stats_replacement(&db, prev_chars, prev_dur, char_count, duration_sec);
        Ok(())
    }

    pub fn history_delete(&self, id: &str) -> SqlResult<()> {
        let mut db = self.conn();
        let db = db.transaction()?;

        let row: Option<(i64, String)> = db.query_row(
            "SELECT list_order, raw_json FROM history_records WHERE id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).ok();

        let (list_order, raw_json) = match row {
            Some(r) => r,
            None => return Ok(()),
        };

        let obj: serde_json::Map<String, Value> = serde_json::from_str(&raw_json).unwrap_or_default();
        let char_count = obj.get("charCount").and_then(|v| v.as_i64()).unwrap_or(0);
        let duration_sec = obj.get("durationSec").and_then(|v| v.as_f64()).unwrap_or(0.0);

        // 后面的记录整体前移一位不是必须的（排序允许有空位），保留是为了和旧数据的形态一致。
        db.execute("DELETE FROM history_records WHERE id = ?1", params![id])?;
        db.execute("UPDATE history_records SET list_order = list_order - 1 WHERE list_order > ?1", params![list_order])?;

        self.update_stats_delta(&db, char_count, duration_sec, -1);
        db.commit()
    }

    pub fn history_set_favorite(&self, id: &str, favorite: bool) -> SqlResult<()> {
        self.history_update(id, &serde_json::json!({ "favorite": favorite }))
    }

    // ─── Collections ───

    fn read_collection(&self, key: &str) -> SqlResult<Value> {
        let table = collection_table(key).ok_or(rusqlite::Error::InvalidParameterName("unknown collection".into()))?;
        let db = self.conn();
        let mut stmt = db.prepare(&format!("SELECT raw_json FROM {} ORDER BY list_order ASC", table))?;
        let rows = stmt.query_map([], |row| {
            let s: String = row.get(0)?;
            Ok(s)
        })?;

        let items: Vec<Value> = rows
            .filter_map(|r| r.ok())
            .filter_map(|s| serde_json::from_str(&s).ok())
            .collect();

        Ok(Value::Array(items))
    }

    fn replace_collection_on(db: &Connection, key: &str, items: &[Value]) -> SqlResult<()> {
        let table = collection_table(key).ok_or(rusqlite::Error::InvalidParameterName(
            "unknown collection".into(),
        ))?;

        db.execute(&format!("DELETE FROM {}", table), [])?;

        for (index, item) in items.iter().enumerate() {
            let obj = item.as_object();
            let id = obj
                .and_then(|o| o.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string();
            let raw_json = serde_json::to_string(item).unwrap_or_else(|_| "{}".to_string());

            match key {
                "history" => {
                    let timestamp = obj
                        .and_then(|o| o.get("timestamp"))
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0);
                    let favorite = obj
                        .and_then(|o| o.get("favorite"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let char_count = obj
                        .and_then(|o| o.get("charCount"))
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0);
                    let duration_sec = obj
                        .and_then(|o| o.get("durationSec"))
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0);
                    let is_empty = obj
                        .and_then(|o| o.get("isEmpty"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let app_id = obj
                        .and_then(|o| o.get("appId"))
                        .and_then(|v| v.as_str());
                    let app_name = obj
                        .and_then(|o| o.get("appName"))
                        .and_then(|v| v.as_str());
                    db.execute(
                        "INSERT INTO history_records (id, list_order, timestamp, favorite, char_count, duration_sec, is_empty, app_id, app_name, raw_json) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                        params![id, index as i64, timestamp, favorite as i32, char_count, duration_sec, is_empty as i32, app_id, app_name, raw_json],
                    )?;
                }
                _ => {
                    // Generic collection insert (manual_corrections, feedback_queue, prompt_presets, app_prompt_rules)
                    let name = obj
                        .and_then(|o| o.get("name"))
                        .and_then(|v| v.as_str());
                    match table {
                        "manual_corrections" => {
                            let created_at = obj
                                .and_then(|o| o.get("createdAt"))
                                .and_then(|v| v.as_i64())
                                .unwrap_or(0);
                            let history_id = obj
                                .and_then(|o| o.get("historyId"))
                                .and_then(|v| v.as_str());
                            db.execute(
                                "INSERT INTO manual_corrections (id, list_order, created_at, history_id, raw_json) VALUES (?1,?2,?3,?4,?5)",
                                params![id, index as i64, created_at, history_id, raw_json],
                            )?;
                        }
                        "feedback_queue" => {
                            let created_at = obj
                                .and_then(|o| o.get("createdAt"))
                                .and_then(|v| v.as_i64())
                                .unwrap_or(0);
                            let history_id = obj
                                .and_then(|o| o.get("historyId"))
                                .and_then(|v| v.as_str());
                            let status = obj
                                .and_then(|o| o.get("status"))
                                .and_then(|v| v.as_str());
                            db.execute(
                                "INSERT INTO feedback_queue (id, list_order, created_at, history_id, status, raw_json) VALUES (?1,?2,?3,?4,?5,?6)",
                                params![id, index as i64, created_at, history_id, status, raw_json],
                            )?;
                        }
                        "prompt_presets" => {
                            db.execute(
                                "INSERT INTO prompt_presets (id, list_order, name, raw_json) VALUES (?1,?2,?3,?4)",
                                params![id, index as i64, name, raw_json],
                            )?;
                        }
                        "app_prompt_rules" => {
                            let app_id = obj
                                .and_then(|o| o.get("appId"))
                                .and_then(|v| v.as_str());
                            let enabled = obj
                                .and_then(|o| o.get("enabled"))
                                .and_then(|v| v.as_bool())
                                .unwrap_or(true);
                            let priority = obj
                                .and_then(|o| o.get("priority"))
                                .and_then(|v| v.as_i64())
                                .unwrap_or(0);
                            db.execute(
                                "INSERT INTO app_prompt_rules (id, list_order, app_id, name, enabled, priority, raw_json) VALUES (?1,?2,?3,?4,?5,?6,?7)",
                                params![id, index as i64, app_id, name, enabled as i32, priority, raw_json],
                            )?;
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(())
    }

    fn replace_collection(&self, key: &str, items: &[Value]) -> SqlResult<()> {
        let db = self.conn();
        Self::replace_collection_on(&db, key, items)
    }

    // ─── Stats helpers ───

    fn update_stats_delta(&self, db: &Connection, char_count: i64, duration_sec: f64, direction: i64) {
        let stats_json: Option<String> = db.query_row(
            "SELECT value_json FROM app_settings WHERE key = 'stats'",
            [], |row| row.get(0),
        ).ok();

        let (mut total_dur, mut total_chars) = parse_stats(&stats_json);
        total_dur = (total_dur + duration_sec * direction as f64).max(0.0);
        total_chars = (total_chars + char_count * direction).max(0);

        let new_stats = serde_json::json!({"totalDurationSec": total_dur, "totalChars": total_chars});
        let now = chrono::Utc::now().timestamp_millis();
        let _ = db.execute(
            "INSERT INTO app_settings (key, value_json, updated_at) VALUES ('stats', ?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
            params![new_stats.to_string(), now],
        );
    }

    fn update_stats_replacement(&self, db: &Connection, prev_chars: i64, prev_dur: f64, next_chars: i64, next_dur: f64) {
        let stats_json: Option<String> = db.query_row(
            "SELECT value_json FROM app_settings WHERE key = 'stats'",
            [], |row| row.get(0),
        ).ok();

        let (mut total_dur, mut total_chars) = parse_stats(&stats_json);
        total_dur = (total_dur - prev_dur + next_dur).max(0.0);
        total_chars = (total_chars - prev_chars + next_chars).max(0);

        let new_stats = serde_json::json!({"totalDurationSec": total_dur, "totalChars": total_chars});
        let now = chrono::Utc::now().timestamp_millis();
        let _ = db.execute(
            "INSERT INTO app_settings (key, value_json, updated_at) VALUES ('stats', ?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
            params![new_stats.to_string(), now],
        );
    }
}

impl Storage {
    /// Migrate data from the Electron app's SQLite database (one-time).
    /// Looks for sayit.db in common Electron userData paths.
    pub fn migrate_from_electron(&self) -> Result<(), String> {
        let db = self.conn();

        // Check if already migrated
        let already: bool = db.query_row(
            "SELECT COUNT(*) > 0 FROM db_meta WHERE key = 'electron_data_migrated_v2'",
            [],
            |row| row.get(0),
        ).unwrap_or(false);

        if already {
            log::info!("Electron data migration already done, skipping");
            return Ok(());
        }

        // Find the Electron DB
        let electron_db_path = Self::find_electron_db();
        let electron_path = match electron_db_path {
            Some(p) => p,
            None => {
                log::info!("No Electron sayit.db found, skipping migration");
                return Ok(());
            }
        };

        log::info!("Found Electron DB at: {:?}", electron_path);

        // Open the Electron DB read-only
        let src = Connection::open_with_flags(
            &electron_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ).map_err(|e| format!("Failed to open Electron DB: {}", e))?;

        // Migrate each table
        let mut migrated_counts: Vec<(String, usize)> = Vec::new();

        // 1. app_settings
        let count = Self::migrate_table_settings(&src, &db);
        migrated_counts.push(("app_settings".into(), count));

        // 2. history_records
        let count = Self::migrate_table_generic(&src, &db, "history_records",
            "id, list_order, timestamp, favorite, char_count, duration_sec, is_empty, app_id, app_name, audio_file_path, raw_json");
        migrated_counts.push(("history_records".into(), count));

        // 3. manual_corrections
        let count = Self::migrate_table_generic(&src, &db, "manual_corrections",
            "id, list_order, created_at, history_id, raw_json");
        migrated_counts.push(("manual_corrections".into(), count));

        // 4. feedback_queue
        let count = Self::migrate_table_generic(&src, &db, "feedback_queue",
            "id, list_order, created_at, history_id, status, raw_json");
        migrated_counts.push(("feedback_queue".into(), count));

        // 5. prompt_presets
        let count = Self::migrate_table_generic(&src, &db, "prompt_presets",
            "id, list_order, name, raw_json");
        migrated_counts.push(("prompt_presets".into(), count));

        // 6. app_prompt_rules
        let count = Self::migrate_table_generic(&src, &db, "app_prompt_rules",
            "id, list_order, app_id, name, enabled, priority, raw_json");
        migrated_counts.push(("app_prompt_rules".into(), count));

        // Mark migration as done
        let now = chrono::Utc::now().timestamp_millis();
        let _ = db.execute(
            "INSERT INTO db_meta (key, value_json, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
            params![
                "electron_data_migrated_v2",
                now.to_string(),
                now
            ],
        );
        let _ = db.execute(
            "INSERT INTO db_meta (key, value_json, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
            params![
                "electron_data_migrated_at",
                now.to_string(),
                now
            ],
        );
        let _ = db.execute(
            "INSERT INTO db_meta (key, value_json, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
            params![
                "electron_db_source_path",
                serde_json::json!(electron_path.to_string_lossy()).to_string(),
                now
            ],
        );

        log::info!("Electron data migration complete: {:?}", migrated_counts);
        Ok(())
    }

    fn find_electron_db() -> Option<PathBuf> {
        // Electron's app.getPath('userData') on Windows is typically:
        //   C:\Users\<user>\AppData\Roaming\<appName>
        // The app name could be "SayIt", "sayit", or "SayIt-dev"
        let roaming = dirs::data_dir()?; // AppData\Roaming
        let candidates = [
            roaming.join("SayIt").join("sayit.db"),
            roaming.join("sayit").join("sayit.db"),
            roaming.join("SayIt-dev").join("sayit.db"),
            roaming.join("sayit-dev").join("sayit.db"),
        ];

        for path in &candidates {
            if path.exists() {
                return Some(path.clone());
            }
        }
        None
    }

    fn migrate_table_settings(src: &Connection, dst: &Connection) -> usize {
        let mut count = 0usize;
        let result = src.prepare("SELECT key, value_json, updated_at FROM app_settings");
        let mut stmt = match result {
            Ok(s) => s,
            Err(_) => return 0,
        };

        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        });

        if let Ok(rows) = rows {
            for row in rows.flatten() {
                let (key, value_json, updated_at) = row;
                // Always overwrite: Electron data takes priority over seed defaults
                let res = dst.execute(
                    "INSERT INTO app_settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
                    params![key, value_json, updated_at],
                );
                if res.is_ok() {
                    count += 1;
                }
            }
        }
        count
    }

    fn migrate_table_generic(src: &Connection, dst: &Connection, table: &str, columns: &str) -> usize {
        // Check if destination table already has data — skip if so
        let dst_count: i64 = dst.query_row(
            &format!("SELECT COUNT(*) FROM {}", table),
            [],
            |row| row.get(0),
        ).unwrap_or(0);

        if dst_count > 0 {
            log::info!("Table {} already has {} rows, skipping", table, dst_count);
            return 0;
        }

        let select_sql = format!("SELECT {} FROM {} ORDER BY list_order ASC", columns, table);
        let mut stmt = match src.prepare(&select_sql) {
            Ok(s) => s,
            Err(e) => {
                log::warn!("Cannot read source table {}: {}", table, e);
                return 0;
            }
        };

        let col_count = columns.split(',').count();
        let placeholders: Vec<String> = (1..=col_count).map(|i| format!("?{}", i)).collect();
        let insert_sql = format!(
            "INSERT OR IGNORE INTO {} ({}) VALUES ({})",
            table, columns, placeholders.join(", ")
        );

        let mut count = 0usize;
        let rows = stmt.query_map([], |row| {
            let mut values: Vec<rusqlite::types::Value> = Vec::with_capacity(col_count);
            for i in 0..col_count {
                values.push(row.get(i)?);
            }
            Ok(values)
        });

        if let Ok(rows) = rows {
            for row in rows.flatten() {
                let params: Vec<&dyn rusqlite::types::ToSql> = row.iter().map(|v| v as &dyn rusqlite::types::ToSql).collect();
                if dst.execute(&insert_sql, params.as_slice()).is_ok() {
                    count += 1;
                }
            }
        }
        count
    }
}

fn parse_stats(json: &Option<String>) -> (f64, i64) {
    match json {
        Some(s) => {
            let v: Value = serde_json::from_str(s).unwrap_or(Value::Null);
            let dur = v.get("totalDurationSec").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let chars = v.get("totalChars").and_then(|v| v.as_i64()).unwrap_or(0);
            (dur, chars)
        }
        None => (0.0, 0),
    }
}

// ─── 备份 / 恢复辅助（导入导出用）───
impl Storage {
    /// 导出 app_settings 为 { key: value } 对象；exclude 中的 key 会被跳过。
    pub fn export_app_settings(&self, exclude: &[&str]) -> Value {
        let db = self.conn();
        let mut map = serde_json::Map::new();
        if let Ok(mut stmt) = db.prepare("SELECT key, value_json FROM app_settings") {
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            });
            if let Ok(rows) = rows {
                for row in rows.flatten() {
                    let (key, value_json) = row;
                    if exclude.contains(&key.as_str()) {
                        continue;
                    }
                    let val: Value = serde_json::from_str(&value_json).unwrap_or(Value::Null);
                    map.insert(key, val);
                }
            }
        }
        Value::Object(map)
    }

    /// 原子应用一组配置：设置 key 与可选集合要么全部成功，要么全部回滚。
    pub fn apply_config_transaction(
        &self,
        app_settings: &serde_json::Map<String, Value>,
        exclude: &[&str],
        prompt_presets: Option<&[Value]>,
        app_prompt_rules: Option<&[Value]>,
    ) -> SqlResult<()> {
        let mut db = self.conn();
        let tx = db.transaction()?;
        let now = chrono::Utc::now().timestamp_millis();

        for (key, value) in app_settings {
            if exclude.contains(&key.as_str()) {
                continue;
            }
            let json_str = serde_json::to_string(value).unwrap_or_else(|_| "null".to_string());
            tx.execute(
                "INSERT INTO app_settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
                params![key, json_str, now],
            )?;
        }

        if let Some(items) = prompt_presets {
            Self::replace_collection_on(&tx, "promptPresets", items)?;
        }
        if let Some(items) = app_prompt_rules {
            Self::replace_collection_on(&tx, "appPromptRules", items)?;
        }

        tx.commit()
    }
}

#[cfg(test)]
mod history_order_tests {
    use super::*;
    use serde_json::json;

    fn ids(storage: &Storage) -> Vec<String> {
        storage
            .history_list(None, false, None, None)
            .iter()
            .map(|r| r["id"].as_str().unwrap().to_string())
            .collect()
    }

    /// 新记录排最前，删掉中间一条后顺序不乱，再加一条仍排最前；统计跟着增减。
    /// 也覆盖「旧库里 list_order 从 0 开始连续」和「新写法取最小值 - 1」混用的情况。
    #[test]
    fn newest_first_survives_add_delete_and_old_rows() {
        let dir = std::env::temp_dir().join(format!("sayit-history-order-{}", uuid::Uuid::new_v4()));
        let storage = Storage::new(dir.join("t.db")).unwrap();
        storage
            .set("history", &json!([{ "id": "old1", "charCount": 1 }, { "id": "old2", "charCount": 1 }]))
            .unwrap();
        storage.history_add(&json!({ "id": "a", "charCount": 3, "durationSec": 1.5 })).unwrap();
        storage.history_add(&json!({ "id": "b", "charCount": 4, "durationSec": 2.0 })).unwrap();
        assert_eq!(ids(&storage), ["b", "a", "old1", "old2"]);

        storage.history_delete("a").unwrap();
        assert_eq!(ids(&storage), ["b", "old1", "old2"]);
        storage.history_add(&json!({ "id": "c", "charCount": 5 })).unwrap();
        assert_eq!(ids(&storage), ["c", "b", "old1", "old2"]);

        let stats = storage.get("stats", None);
        assert_eq!(stats["totalChars"], json!(4 + 5));

        let page = storage.history_list(None, false, Some(2), Some(1));
        assert_eq!(page.iter().map(|r| r["id"].as_str().unwrap()).collect::<Vec<_>>(), ["b", "old1"]);

        drop(storage);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    #[test]
    fn corrupt_database_is_moved_aside_and_a_fresh_one_opens() {
        let dir = std::env::temp_dir().join(format!("sayit-recovery-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("sayit.db");
        fs::write(&db, b"this is not a sqlite database at all, just garbage bytes").unwrap();

        let (storage, recovery) = Storage::open_or_recover(db.clone());
        match recovery {
            Some(StorageRecovery::MovedAside { backup, .. }) => {
                assert!(backup.exists());
                assert_eq!(fs::read(&backup).unwrap(), b"this is not a sqlite database at all, just garbage bytes");
            }
            other => panic!("expected MovedAside, got {other:?}"),
        }
        storage.set("overlayWidth", &serde_json::json!("long")).unwrap();
        assert_eq!(storage.get("overlayWidth", None), serde_json::json!("long"));

        drop(storage);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn healthy_database_needs_no_recovery() {
        let dir = std::env::temp_dir().join(format!("sayit-recovery-{}", uuid::Uuid::new_v4()));
        let (storage, recovery) = Storage::open_or_recover(dir.join("sayit.db"));
        assert!(recovery.is_none());
        drop(storage);
        let _ = fs::remove_dir_all(&dir);
    }

    // ── 以下为 VoiceHub 补充：`open_or_recover` 不得在没坏的时候动文件，也不得拆散主库与 WAL ──
    //
    // 分两层测。集成层（真的走一遍 open_or_recover）只覆盖能稳定复现的情形：库被独占、
    // 库移不动、内存库、停在半路的移动。「损坏的库 + 还在的 WAL」在集成层没法稳定造——SQLite
    // 在那次失败的打开里自己就会合并或删除 WAL（连接关闭时检查点是它的正常行为），等不到保全
    // 逻辑插手。所以成组移动与回滚直接对 move_aside 做单元测试，用普通文件。「WAL 查不到」和
    // 「主库改回去也失败」在真实文件系统上没有可插入的时机，用测试专用的故障注入点来造。

    use std::path::Path;

    fn scratch_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sayit-recovery-{tag}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 目录里所有文件名，排序后比较。
    fn listing(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn in_memory(recovery: &Option<StorageRecovery>) -> InMemoryCause {
        match recovery {
            Some(StorageRecovery::InMemory { cause, .. }) => cause.clone(),
            other => panic!("expected InMemory, got {other:?}"),
        }
    }

    /// 用 SQLite 的数字结果码造一个错误。（不能用 `ErrorCode as i32`：那个枚举没有显式赋值，
    /// 序号并不是 SQLite 的结果码。）返回 (错误, 它实际对应的 ErrorCode)，让调用方先核对夹具。
    fn sqlite(code: i32) -> (rusqlite::Error, rusqlite::ErrorCode) {
        let ffi_error = rusqlite::ffi::Error::new(code);
        let mapped = ffi_error.code;
        (rusqlite::Error::SqliteFailure(ffi_error, None), mapped)
    }

    /// 只有 SQLite 明确说「这不是数据库 / 已损坏」才能动文件。其余一律不动：
    /// 把一个好端端的库当成坏的移走，用户看到的是设置和历史全部消失。
    #[test]
    fn only_confirmed_corruption_counts_as_corrupt() {
        let cases: [(i32, rusqlite::ErrorCode, &str); 10] = [
            (rusqlite::ffi::SQLITE_NOTADB, rusqlite::ErrorCode::NotADatabase, "corrupt"),
            (rusqlite::ffi::SQLITE_CORRUPT, rusqlite::ErrorCode::DatabaseCorrupt, "corrupt"),
            (rusqlite::ffi::SQLITE_BUSY, rusqlite::ErrorCode::DatabaseBusy, "unavailable"),
            (rusqlite::ffi::SQLITE_LOCKED, rusqlite::ErrorCode::DatabaseLocked, "unavailable"),
            (rusqlite::ffi::SQLITE_READONLY, rusqlite::ErrorCode::ReadOnly, "unavailable"),
            (rusqlite::ffi::SQLITE_PERM, rusqlite::ErrorCode::PermissionDenied, "unavailable"),
            (rusqlite::ffi::SQLITE_CANTOPEN, rusqlite::ErrorCode::CannotOpen, "unavailable"),
            (rusqlite::ffi::SQLITE_FULL, rusqlite::ErrorCode::DiskFull, "unavailable"),
            (rusqlite::ffi::SQLITE_IOERR, rusqlite::ErrorCode::SystemIoFailure, "unavailable"),
            (rusqlite::ffi::SQLITE_ERROR, rusqlite::ErrorCode::Unknown, "unavailable"),
        ];
        for (code, expected_code, expected) in cases {
            let (error, actual_code) = sqlite(code);
            assert_eq!(actual_code, expected_code, "fixture: result code {code} did not build the intended ErrorCode");
            let corrupt = matches!(classify_open_failure(&error), OpenFailure::Corrupt);
            assert_eq!(if corrupt { "corrupt" } else { "unavailable" }, expected, "result code {code} ({expected_code:?})");
        }
        // 不是 SQLite 报的错（比如路径问题）同样不动文件。
        assert!(matches!(classify_open_failure(&rusqlite::Error::InvalidPath(PathBuf::from("x"))), OpenFailure::Unavailable));
    }

    /// 三个普通文件：主库、它的 WAL、它的索引。内容随意，这里只测文件怎么移动。
    fn plain_db_files(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let dir = scratch_dir(tag);
        let db = dir.join("sayit.db");
        let backup = dir.join("sayit.db.corrupt-test").join("sayit.db");
        fs::write(&db, b"main database file").unwrap();
        fs::write(side_path(&db, "-wal"), b"committed transactions").unwrap();
        fs::write(side_path(&db, "-shm"), b"wal index").unwrap();
        (dir, db, backup)
    }

    #[test]
    fn move_aside_keeps_database_wal_and_index_together() {
        let (dir, db, backup) = plain_db_files("move-all");

        let outcome = move_aside(&db, &backup);

        assert!(matches!(outcome, MoveOutcome::Moved));
        assert_eq!(fs::read(&backup).unwrap(), b"main database file");
        assert_eq!(fs::read(side_path(&backup, "-wal")).unwrap(), b"committed transactions");
        assert_eq!(fs::read(side_path(&backup, "-shm")).unwrap(), b"wal index");
        assert!(listing(&dir).iter().all(|name| name.starts_with("sayit.db.corrupt-test")), "{:?}", listing(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    /// 打开一个文件句柄但不共享「删除」，于是它在句柄放掉之前不能被改名。
    #[cfg(windows)]
    fn hold_against_rename(path: &Path) -> fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ | FILE_SHARE_WRITE：别人照常能读写，只是不能改名或删除。
        fs::OpenOptions::new().read(true).share_mode(0x1 | 0x2).open(path).unwrap()
    }

    /// 主库改不了名，而 WAL 可以：必须一个都不动。只移走 WAL 会丢掉里面已提交的事务。
    #[test]
    #[cfg(windows)]
    fn move_aside_touches_nothing_when_the_database_cannot_be_renamed() {
        let (dir, db, backup) = plain_db_files("db-locked");
        let held = hold_against_rename(&db);

        let outcome = move_aside(&db, &backup);

        assert!(matches!(outcome, MoveOutcome::NotMoved(_)), "{outcome:?}");
        assert_eq!(fs::read(&db).unwrap(), b"main database file");
        assert_eq!(fs::read(side_path(&db, "-wal")).unwrap(), b"committed transactions", "the WAL must stay beside its database");
        assert_eq!(fs::read(side_path(&db, "-shm")).unwrap(), b"wal index");
        assert_eq!(listing(&dir), vec!["sayit.db", "sayit.db-shm", "sayit.db-wal"]);

        drop(held);
        let _ = fs::remove_dir_all(&dir);
    }

    /// 主库改了名，WAL 却移不动：把主库改回去。既不留下被拆开的旧库，也不给调用方留下
    /// 「已经移走」的假象去建新库。
    #[test]
    #[cfg(windows)]
    fn move_aside_puts_the_database_back_when_the_wal_cannot_move() {
        let (dir, db, backup) = plain_db_files("wal-locked");
        let held = hold_against_rename(&side_path(&db, "-wal"));

        let outcome = move_aside(&db, &backup);

        let reason = match outcome {
            MoveOutcome::PutBack(reason) => reason,
            other => panic!("expected PutBack, got {other:?}"),
        };
        assert!(reason.contains("write-ahead log"), "the reason must say which step failed: {reason}");
        assert_eq!(fs::read(&db).unwrap(), b"main database file", "the renamed database must be put back");
        assert!(!backup.exists(), "no half-finished backup may be left behind");
        assert_eq!(fs::read(side_path(&db, "-wal")).unwrap(), b"committed transactions");
        assert_eq!(listing(&dir), vec!["sayit.db", "sayit.db-shm", "sayit.db-wal"]);

        drop(held);
        let _ = fs::remove_dir_all(&dir);
    }

    /// WAL 移不走，主库也改不回去：结果必须如实说「分在两处」，而不是并进「没动」里。
    /// 两次改名在同一个函数里紧接着发生，真实文件系统上没有插进来的时机，所以用注入点。
    #[test]
    fn move_aside_reports_two_places_when_the_database_cannot_be_put_back() {
        let (dir, db, backup) = plain_db_files("split");
        FAIL_WAL_RENAME.with(|flag| flag.set(true));
        FAIL_ROLLBACK.with(|flag| flag.set(true));

        let outcome = move_aside(&db, &backup);

        let (pending, wal) = match outcome {
            MoveOutcome::Split { backup: pending, wal, reason } => {
                assert_eq!(pending, pending_database(&db));
                assert!(reason.contains(pending.to_str().unwrap()), "the reason must name where the database now sits: {reason}");
                (pending, wal)
            }
            other => panic!("expected Split, got {other:?}"),
        };
        assert_eq!(wal, side_path(&db, "-wal"));
        assert_eq!(fs::read(&pending).unwrap(), b"main database file", "the database stays where the first rename put it");
        assert!(!db.exists());
        assert_eq!(fs::read(side_path(&db, "-wal")).unwrap(), b"committed transactions");
        let recovered = Storage::finish_interrupted_move(&db).unwrap().unwrap();
        assert_eq!(fs::read(&recovered).unwrap(), b"main database file");
        assert_eq!(fs::read(side_path(&recovered, "-wal")).unwrap(), b"committed transactions");
        let _ = fs::remove_dir_all(&dir);
    }

    /// WAL 查不到不等于没有 WAL（没权限、I/O 错误时 `exists()` 也说「不在」）。只有改名时
    /// 明确遇到「没有这个文件」才能当作没有，其余都按移不动处理。
    #[test]
    fn a_wal_that_cannot_be_renamed_is_not_mistaken_for_no_wal() {
        let (dir, db, backup) = plain_db_files("wal-unreadable");
        FAIL_WAL_RENAME.with(|flag| flag.set(true));

        let outcome = move_aside(&db, &backup);

        assert!(matches!(outcome, MoveOutcome::PutBack(_)), "{outcome:?}");
        assert!(!backup.exists());
        assert_eq!(fs::read(&db).unwrap(), b"main database file");
        assert_eq!(listing(&dir), vec!["sayit.db", "sayit.db-shm", "sayit.db-wal"]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// WAL 已经不在了（SQLite 关闭连接时通常会把它合并掉）：只移主库，照常成功。
    #[test]
    fn move_aside_succeeds_without_a_wal() {
        let (dir, db, backup) = plain_db_files("no-wal");
        fs::remove_file(side_path(&db, "-wal")).unwrap();
        fs::remove_file(side_path(&db, "-shm")).unwrap();

        assert!(matches!(move_aside(&db, &backup), MoveOutcome::Moved));

        assert_eq!(fs::read(&backup).unwrap(), b"main database file");
        assert!(!db.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    /// 库确实坏了，但主库被别的程序占着改不了名：换内存库启动，原文件原地不动，
    /// 最要紧的是不能在原路径上建一个新库把现场盖掉。
    #[test]
    #[cfg(windows)]
    fn corrupt_database_that_cannot_be_renamed_is_left_in_place() {
        let dir = scratch_dir("corrupt-locked");
        let db = dir.join("sayit.db");
        fs::write(&db, b"this is not a sqlite database at all, just garbage bytes").unwrap();
        let held = hold_against_rename(&db);

        let (storage, recovery) = Storage::open_or_recover(db.clone());

        assert!(matches!(in_memory(&recovery), InMemoryCause::DamagedNotMoved));
        assert!(!storage.is_persistent());
        assert_eq!(fs::read(&db).unwrap(), b"this is not a sqlite database at all, just garbage bytes");
        assert_eq!(listing(&dir), vec!["sayit.db"], "no new database and no backup may appear");
        // 内存库本身照常可用。
        storage.set("overlayWidth", &serde_json::json!("long")).unwrap();

        drop(storage);
        drop(held);
        let _ = fs::remove_dir_all(&dir);
    }

    /// 两半分在两处：本次不建新库，提示里给出两个位置。否则用户照着「原文件没动」去找，
    /// 原路径上什么都没有，而缺了 WAL 的主库躺在备份的名字下。
    #[test]
    fn a_split_move_runs_on_memory_and_names_both_halves() {
        let dir = scratch_dir("split-start");
        let db = dir.join("sayit.db");
        fs::write(&db, b"this is not a sqlite database at all, just garbage bytes").unwrap();
        FAIL_WAL_RENAME.with(|flag| flag.set(true));
        FAIL_ROLLBACK.with(|flag| flag.set(true));

        let (storage, recovery) = Storage::open_or_recover(db.clone());

        match in_memory(&recovery) {
            InMemoryCause::Split { backup, wal } => {
                assert_eq!(fs::read(&backup).unwrap(), b"this is not a sqlite database at all, just garbage bytes");
                assert_eq!(wal, side_path(&db, "-wal"));
            }
            other => panic!("expected Split, got {other:?}"),
        }
        assert!(!storage.is_persistent());
        assert!(!db.exists(), "no fresh database may be created while the halves are apart");
        drop(storage);
        let _ = fs::remove_dir_all(&dir);
    }

    /// 上一次移动停在半路（进程被杀，或者回滚也失败）：主库已被移走，旧 WAL 还在原位。
    /// 下次启动先把 WAL 挪到那份备份旁边，再建新库——直接建的话 SQLite 会把这个旧 WAL
    /// 当成新库的日志回放。
    #[test]
    fn an_interrupted_move_is_completed_on_the_next_start() {
        let dir = scratch_dir("interrupted");
        let db = dir.join("sayit.db");
        let pending = pending_database(&db);
        fs::create_dir(pending.parent().unwrap()).unwrap();
        fs::write(&pending, b"old database").unwrap();
        fs::write(side_path(&db, "-wal"), b"committed transactions").unwrap();
        fs::write(side_path(&db, "-shm"), b"wal index").unwrap();

        let (storage, recovery) = Storage::open_or_recover(db.clone());

        let backup = match recovery {
            Some(StorageRecovery::MovedAside { backup, error }) => {
                assert!(error.contains("interrupted"), "{error}");
                backup
            }
            other => panic!("expected MovedAside, got {other:?}"),
        };
        assert!(!pending.parent().unwrap().exists());
        assert_eq!(fs::read(&backup).unwrap(), b"old database");
        assert_eq!(fs::read(side_path(&backup, "-wal")).unwrap(), b"committed transactions", "the WAL is reunited with the database it belongs to");
        assert_eq!(fs::read(side_path(&backup, "-shm")).unwrap(), b"wal index");
        storage.set("overlayWidth", &serde_json::json!("wide")).unwrap();
        assert_eq!(storage.get("overlayWidth", None), serde_json::json!("wide"));
        drop(storage);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_interrupted_archive_preserves_the_wal_already_in_the_recovery_directory() {
        let dir = scratch_dir("interrupted-archive");
        let db = dir.join("sayit.db");
        let pending = pending_database(&db);
        fs::create_dir(pending.parent().unwrap()).unwrap();
        fs::write(&pending, b"old database").unwrap();
        fs::write(side_path(&pending, "-wal"), b"its original WAL").unwrap();
        fs::write(side_path(&db, "-wal"), b"unrelated orphan WAL").unwrap();

        let (storage, recovery) = Storage::open_or_recover(db);

        let Some(StorageRecovery::MovedAside { backup, .. }) = recovery else {
            panic!("expected a completed recovery, got {recovery:?}");
        };
        assert!(storage.is_persistent());
        assert_eq!(fs::read(side_path(&backup, "-wal")).unwrap(), b"its original WAL");
        let kept = listing(&dir).into_iter().find(|name| name.starts_with("sayit.db-wal.orphan-")).unwrap();
        assert_eq!(fs::read(dir.join(kept)).unwrap(), b"unrelated orphan WAL");
        drop(storage);
        let _ = fs::remove_dir_all(&dir);
    }

    /// 孤儿 WAL 找不到对应的主库备份（比如有人只删了主库）：照样挪开，改成带 orphan 的名字，不删。
    #[test]
    fn an_orphan_wal_without_a_backup_is_kept_under_its_own_name() {
        let dir = scratch_dir("orphan");
        let db = dir.join("sayit.db");
        fs::write(side_path(&db, "-wal"), b"committed transactions").unwrap();

        let (storage, recovery) = Storage::open_or_recover(db.clone());

        assert!(recovery.is_none(), "the app damaged nothing here, so there is nothing to announce: {recovery:?}");
        let kept: Vec<String> = listing(&dir).into_iter().filter(|name| name.starts_with("sayit.db-wal.orphan-")).collect();
        assert_eq!(kept.len(), 1, "{:?}", listing(&dir));
        assert_eq!(fs::read(dir.join(&kept[0])).unwrap(), b"committed transactions");
        storage.set("overlayWidth", &serde_json::json!("wide")).unwrap();
        drop(storage);
        let _ = fs::remove_dir_all(&dir);
    }

    /// 备份旁边已经有自己的 WAL：那次移动是完整的，眼前的孤儿 WAL 与它无关，不能改名盖上去。
    #[test]
    fn an_orphan_wal_never_overwrites_the_wal_of_a_complete_backup() {
        let dir = scratch_dir("orphan-unrelated");
        let db = dir.join("sayit.db");
        let backup = dir.join("sayit.db.corrupt-20260101-000000-000");
        fs::write(&backup, b"old database").unwrap();
        fs::write(side_path(&backup, "-wal"), b"the backup's own write-ahead log").unwrap();
        fs::write(side_path(&db, "-wal"), b"stray write-ahead log").unwrap();

        let (storage, _) = Storage::open_or_recover(db.clone());

        assert_eq!(fs::read(side_path(&backup, "-wal")).unwrap(), b"the backup's own write-ahead log");
        let kept: Vec<String> = listing(&dir).into_iter().filter(|name| name.starts_with("sayit.db-wal.orphan-")).collect();
        assert_eq!(kept.len(), 1, "{:?}", listing(&dir));
        assert_eq!(fs::read(dir.join(&kept[0])).unwrap(), b"stray write-ahead log");
        drop(storage);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_orphan_wal_is_independent_of_a_single_unmarked_backup() {
        let dir = scratch_dir("orphan-single-backup");
        let db = dir.join("sayit.db");
        let old_backup = dir.join("sayit.db.corrupt-20260101-000000-000");
        fs::write(&old_backup, b"older database without a WAL").unwrap();
        fs::write(side_path(&db, "-wal"), b"current database WAL").unwrap();

        let (storage, recovery) = Storage::open_or_recover(db);

        assert!(recovery.is_none(), "the historical backup is unrelated: {recovery:?}");
        assert!(storage.is_persistent());
        assert!(!side_path(&old_backup, "-wal").exists());
        let kept = listing(&dir).into_iter().find(|name| name.starts_with("sayit.db-wal.orphan-")).unwrap();
        assert_eq!(fs::read(dir.join(kept)).unwrap(), b"current database WAL");
        drop(storage);
        let _ = fs::remove_dir_all(&dir);
    }

    /// 多份备份都在等 WAL 时拿不准归属：宁可不配对，孤儿 WAL 独立保留，谁也不盖。
    ///（乱配会把两份不同来源的数据呈现成一套恢复材料。）
    #[test]
    fn an_ambiguous_orphan_wal_is_kept_under_its_own_name() {
        let dir = scratch_dir("orphan-ambiguous");
        let db = dir.join("sayit.db");
        let older = dir.join("sayit.db.corrupt-20260101-000000-000");
        let newer = dir.join("sayit.db.corrupt-20260102-000000-000");
        fs::write(&older, b"older database").unwrap();
        fs::write(&newer, b"newer database").unwrap();
        fs::write(side_path(&db, "-wal"), b"committed transactions").unwrap();

        let (storage, recovery) = Storage::open_or_recover(db.clone());

        assert!(recovery.is_none(), "nothing was damaged here, so there is nothing to announce: {recovery:?}");
        assert_eq!(fs::read(&older).unwrap(), b"older database");
        assert_eq!(fs::read(&newer).unwrap(), b"newer database");
        let kept: Vec<String> = listing(&dir).into_iter().filter(|name| name.starts_with("sayit.db-wal.orphan-")).collect();
        assert_eq!(kept.len(), 1, "{:?}", listing(&dir));
        assert_eq!(fs::read(dir.join(&kept[0])).unwrap(), b"committed transactions");
        drop(storage);
        let _ = fs::remove_dir_all(&dir);
    }

    /// 孤儿 WAL 挪不开：宁可不建库（用内存库），也不在它旁边建。
    #[test]
    #[cfg(windows)]
    fn an_orphan_wal_that_cannot_be_moved_blocks_a_new_database() {
        let dir = scratch_dir("orphan-stuck");
        let db = dir.join("sayit.db");
        fs::write(side_path(&db, "-wal"), b"committed transactions").unwrap();
        let held = hold_against_rename(&side_path(&db, "-wal"));

        let (storage, recovery) = Storage::open_or_recover(db.clone());

        assert!(
            matches!(in_memory(&recovery), InMemoryCause::StrandedWal { wal } if wal == side_path(&db, "-wal")),
            "{recovery:?}"
        );
        assert!(!storage.is_persistent());
        assert!(!db.exists(), "a fresh database must not be created beside the stranded write-ahead log");
        assert_eq!(fs::read(side_path(&db, "-wal")).unwrap(), b"committed transactions");
        drop(storage);
        drop(held);
        let _ = fs::remove_dir_all(&dir);
    }

    /// 「打不开，但文件可以改名」——这才轮得到分类逻辑来保护数据。
    /// 被独占的场景里 SQLite 自己的文件句柄就让改名失败，数据是被文件锁顺带保住的；
    /// 这里没有任何东西挡着改名，全靠「没坏就不动」那条判断。
    #[test]
    fn unopenable_but_renameable_path_is_not_mistaken_for_a_damaged_database() {
        let dir = scratch_dir("unopenable");
        let db = dir.join("sayit.db");
        // 让 SQLite 报「打不开」而不是「已损坏」：路径上放一个目录。目录是可以改名的。
        fs::create_dir(&db).unwrap();
        fs::write(db.join("precious.txt"), b"user data living at the database path").unwrap();

        let (storage, recovery) = Storage::open_or_recover(db.clone());

        assert!(matches!(in_memory(&recovery), InMemoryCause::Unavailable { moved_wal: None }), "{recovery:?}");
        assert!(db.is_dir(), "nothing may be moved away");
        assert_eq!(fs::read(db.join("precious.txt")).unwrap(), b"user data living at the database path");
        assert_eq!(listing(&dir), vec!["sayit.db"], "and nothing new may be created beside it");

        drop(storage);
        let _ = fs::remove_dir_all(&dir);
    }

    /// 被另一个连接独占着：库没有坏，只是此刻打不开。上游把这种情况也当成「损坏」去改名，
    /// 被占用的那一下，用户的设置和历史就被移走了。
    #[test]
    fn locked_database_is_left_untouched_and_opens_normally_once_released() {
        let dir = scratch_dir("locked");
        let db = dir.join("sayit.db");
        Storage::new(db.clone())
            .unwrap()
            .set("overlayWidth", &serde_json::json!("wide"))
            .unwrap();
        let holder = Connection::open(&db).unwrap();
        holder.execute_batch("PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE;").unwrap();
        let before = listing(&dir);

        let (storage, recovery) = Storage::open_or_recover(db.clone());

        assert!(matches!(in_memory(&recovery), InMemoryCause::Unavailable { moved_wal: None }), "{recovery:?}");
        assert!(!storage.is_persistent());
        assert_eq!(listing(&dir), before, "nothing may be renamed, added or removed");
        // 内存库本身照常可用。
        storage.set("overlayWidth", &serde_json::json!("narrow")).unwrap();
        drop(storage);

        holder.execute_batch("ROLLBACK;").unwrap();
        drop(holder);
        let (storage, recovery) = Storage::open_or_recover(db.clone());
        assert!(recovery.is_none());
        assert_eq!(storage.get("overlayWidth", None), serde_json::json!("wide"), "the user's data survived untouched");
        drop(storage);
        let _ = fs::remove_dir_all(&dir);
    }

    /// 旧版把「改表」和「登记版本」分开提交，中途被打断就留下一份「列在、版本没登记」的库。
    /// 再跑一次 `ALTER TABLE` 会报列重复——那不是页损坏，不能因此每次启动都用临时空库，
    /// 而且它自己永远不会好。
    #[test]
    fn a_half_registered_migration_is_repaired_instead_of_locking_the_user_out() {
        let dir = scratch_dir("half-migrated");
        let db = dir.join("sayit.db");
        Storage::new(db.clone()).unwrap().set("overlayWidth", &serde_json::json!("wide")).unwrap();
        let raw = Connection::open(&db).unwrap();
        raw.execute("DELETE FROM schema_migrations WHERE version = 2", []).unwrap();
        drop(raw);

        let (storage, recovery) = Storage::open_or_recover(db.clone());

        assert!(recovery.is_none(), "a repaired database is not a recovery: {recovery:?}");
        assert!(storage.is_persistent());
        assert_eq!(storage.get("overlayWidth", None), serde_json::json!("wide"));
        let registered: i64 = storage
            .conn()
            .query_row("SELECT COUNT(*) FROM schema_migrations WHERE version = 2", [], |row| row.get(0))
            .unwrap();
        assert_eq!(registered, 1);
        storage.history_add(&serde_json::json!({ "id": "a", "audioFilePath": "a.wav" })).unwrap();
        assert_eq!(storage.history_list(None, false, None, None).len(), 1);
        drop(storage);
        let _ = fs::remove_dir_all(&dir);
    }

    /// 结构性检查：两个迁移的改表和登记都落在同一个事务里。这个性质没法用行为测试证伪
    /// （造不出「改表成功、登记失败」的真实时机），所以直接读自己的源码。
    #[test]
    fn migrations_and_their_registration_share_one_transaction() {
        let source = include_str!("mod.rs");
        let body = source
            .split_once("fn apply_migrations(&self)")
            .expect("apply_migrations")
            .1
            .split_once("fn record_migration(")
            .expect("record_migration")
            .0;
        let tx = body.find("let tx = db.transaction()?;").expect("the transaction");
        let commit = body.find("tx.commit()").expect("the commit");
        for statement in [
            "include_str!(\"migration_001.sql\")",
            "ALTER TABLE history_records ADD COLUMN audio_file_path TEXT;",
            "Self::record_migration(&tx, 1,",
            "Self::record_migration(&tx, 2,",
        ] {
            let at = body.find(statement).unwrap_or_else(|| panic!("{statement} is gone"));
            assert!(tx < at && at < commit, "{statement} must run inside the transaction");
        }
    }

    /// 完全没有历史表的下限情形也要能起来：迁移 1 建表、迁移 2 加列，走完之后历史可写。
    #[test]
    fn a_database_without_any_migration_starts_cleanly() {
        let dir = scratch_dir("no-migrations");
        let db = dir.join("sayit.db");
        Connection::open(&db).unwrap().execute_batch("CREATE TABLE keepme (x INTEGER); INSERT INTO keepme VALUES (1);").unwrap();

        let storage = Storage::new(db.clone()).unwrap();

        storage.history_add(&serde_json::json!({ "id": "a", "audioFilePath": "a.wav" })).unwrap();
        let kept: i64 = storage.conn().query_row("SELECT x FROM keepme", [], |row| row.get(0)).unwrap();
        assert_eq!(kept, 1, "tables the app does not know about are left alone");
        drop(storage);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn in_memory_storage_refuses_imports() {
        let memory = Storage::new(PathBuf::from(":memory:")).unwrap();
        assert!(!memory.is_persistent());
        assert!(memory.require_persistent().is_err());

        let dir = scratch_dir("persistent");
        let disk = Storage::new(dir.join("sayit.db")).unwrap();
        assert!(disk.is_persistent());
        assert!(disk.require_persistent().is_ok());
        drop(disk);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn poisoned_lock_does_not_break_later_reads() {
        let dir = std::env::temp_dir().join(format!("sayit-recovery-{}", uuid::Uuid::new_v4()));
        let storage = std::sync::Arc::new(Storage::new(dir.join("sayit.db")).unwrap());
        let s2 = storage.clone();
        let _ = std::thread::spawn(move || {
            let _guard = s2.db.lock().unwrap();
            panic!("simulated panic while holding the database lock");
        })
        .join();
        assert!(storage.db.is_poisoned());
        storage.set("k", &serde_json::json!(1)).unwrap();
        assert_eq!(storage.get("k", None), serde_json::json!(1));
        let _ = fs::remove_dir_all(&dir);
    }
}
