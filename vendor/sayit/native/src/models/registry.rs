// 模型管理 Tauri commands

use super::catalog::{self, LocalModelInfo, ModelInfo};
use super::downloader;
use crate::storage::Storage;
use serde::Serialize;
use std::io::Write;
use std::path::Path;
use tauri::AppHandle;

use crate::error_protocol;

/// 列出所有可用模型
#[tauri::command]
pub fn list_available_models() -> Vec<ModelInfo> {
    let mut models = catalog::get_available_models();
    // VoiceHub：用户自定义的 GGUF 模型排在列表最前（models/custom.rs）。
    if let Some(custom) = super::custom::model_info() { models.insert(0, custom); }
    models
}

/// 列出已下载的本地模型
#[tauri::command]
pub fn list_downloaded_models() -> Vec<LocalModelInfo> {
    let models_root = downloader::models_dir();
    if !models_root.exists() {
        // VoiceHub：models 目录还没建时，自定义 GGUF 模型（放在用户自己的位置）照样可用。
        return super::custom::local_info().into_iter().collect();
    }

    let catalog = catalog::get_available_models();
    let mut result = vec![];

    for model in &catalog {
        let model_path = downloader::model_dir(&model.id);
        if !model_path.exists() {
            continue;
        }

        // 检查所有文件是否都已下载
        let mut complete = true;
        let mut actual_size: u64 = 0;

        if let Some(source) = model.sources.first() {
            // 与上游行为等价：原外层循环体末尾无条件 break（只检查第一个 source），
            // 直写 first() 消除"从不循环"的 deny 级 clippy 告警。
            for file in &source.files {
                let file_path = model_path.join(&file.name);
                if file_path.exists() {
                    actual_size += std::fs::metadata(&file_path)
                        .map(|m| m.len())
                        .unwrap_or(0);
                } else {
                    complete = false;
                }
            }
        }

        if actual_size > 0 {
            result.push(LocalModelInfo {
                id: model.id.clone(),
                name: model.name.clone(),
                model_type: model.model_type.clone(),
                total_size_bytes: actual_size,
                path: model_path.to_string_lossy().to_string(),
                complete,
            });
        }
    }

    // VoiceHub：自定义 GGUF 模型（models/custom.rs）。
    if let Some(custom) = super::custom::local_info() { result.push(custom); }
    result
}

/// 下载模型
#[tauri::command]
pub async fn download_model(
    app: AppHandle,
    model_id: String,
    source: String,
) -> Result<(), String> {
    let catalog = catalog::get_available_models();
    let model = catalog
        .iter()
        .find(|m| m.id == model_id)
        .ok_or_else(|| error_protocol::encode("download_failed", format!("Unknown model: {}", model_id)))?;

    let dest_dir = downloader::model_dir(&model_id);
    let _download_lease = downloader::acquire_model_path(&dest_dir)?;

    let download_source = model
        .sources
        .iter()
        .find(|s| s.source == source)
        .or_else(|| model.sources.first())
        .ok_or_else(|| error_protocol::encode("download_network", format!("Model {} has no available download source", model_id)))?;

    let file_count = download_source.files.len() as u32;
    for (i, file) in download_source.files.iter().enumerate() {
        downloader::download_file(
            app.clone(),
            &model_id,
            &file.name,
            &file.url,
            file.size_bytes,
            file.sha256.as_deref(),
            &dest_dir,
            (i + 1) as u32,
            file_count,
        )
        .await?;
    }

    // 写入 meta.json
    let meta = serde_json::json!({
        "id": model.id,
        "name": model.name,
        "model_type": model.model_type,
        "source": &source,
        "downloaded_at": chrono::Utc::now().to_rfc3339(),
    });
    let meta_path = dest_dir.join("meta.json");
    std::fs::write(&meta_path, serde_json::to_string_pretty(&meta).unwrap_or_default())
        .map_err(|e| error_protocol::encode("download_failed", format!("Failed to write meta.json: {}", e)))?;

    Ok(())
}

/// 删除已下载的模型
#[tauri::command]
pub fn delete_model(model_id: String) -> Result<(), String> {
    // VoiceHub：自定义 GGUF 模型留在用户自己的位置，不接受删除；换模型 = 重新选文件。
    if model_id == super::custom::ID { return Err("Custom models remain in their original location; select another file to change models".into()); }
    let model_path = downloader::checked_model_dir(&model_id)?;
    let _delete_lease = downloader::acquire_model_path(&model_path)?;
    let model = catalog::get_available_models().into_iter()
        .find(|model| model.id == model_id)
        .ok_or_else(|| "Unknown built-in model".to_string())?;
    delete_builtin_files(&model_path, &model).map_err(|e| format!("Failed to delete model: {e}"))
}

// 模型目录也可能混有用户文件。仅删除已知文件，保留目录内的其它内容。
fn delete_builtin_files(dir: &Path, model: &ModelInfo) -> std::io::Result<()> {
    use std::fs;
    use std::io::ErrorKind;
    let meta = match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    if is_link_or_junction(&meta) || !meta.is_dir() {
        return Err(ErrorKind::InvalidInput.into());
    }
    if let Some(source) = model.sources.first() {
        for file in &source.files {
            match fs::remove_file(dir.join(&file.name)) {
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                result => result?,
            }
        }
    }
    if read_matching_meta(dir, &model.id).is_some() {
        fs::remove_file(dir.join(META_FILE_NAME))?;
    }
    match fs::remove_dir(dir) {
        Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty => Ok(()),
        result => result,
    }
}

/// 打开模型存储目录
#[tauri::command]
pub fn open_models_folder() -> Result<String, String> {
    let dir = downloader::models_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("Failed to create directory: {}", e))?;
    let path = dir.to_string_lossy().to_string();
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer").arg(&path).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(&path).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(&path).spawn();
    }
    Ok(path)
}

/// 模型存储位置信息（供设置页展示）
#[derive(Debug, Clone, Serialize)]
pub struct ModelsDirInfo {
    /// 当前生效的模型根目录
    pub current: String,
    /// 默认模型根目录
    pub default_dir: String,
    /// 当前是否为用户自定义（非默认）
    pub is_custom: bool,
}

/// 查询当前模型存储位置
#[tauri::command]
pub fn get_models_dir() -> ModelsDirInfo {
    let current = downloader::models_dir();
    let default_dir = downloader::default_models_dir();
    ModelsDirInfo {
        is_custom: current != default_dir,
        current: current.to_string_lossy().to_string(),
        default_dir: default_dir.to_string_lossy().to_string(),
    }
}

const META_FILE_NAME: &str = "meta.json";

/// 链接 / Windows junction（以及其它重解析点）都不当作普通目录或文件跟随。
fn is_link_or_junction(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

fn is_plain_file_name(name: &str) -> bool {
    use std::path::Component;
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.chars().any(|c| c == '/' || c == '\\' || c == '\0')
        && {
            let mut components = Path::new(name).components();
            matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
        }
}

fn read_matching_meta(model_dir: &Path, model_id: &str) -> Option<Vec<u8>> {
    let meta_path = model_dir.join(META_FILE_NAME);
    let meta = std::fs::symlink_metadata(&meta_path).ok()?;
    if is_link_or_junction(&meta) || !meta.is_file() || meta.len() > 64 * 1024 {
        return None;
    }
    let bytes = std::fs::read(&meta_path).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    (value.get("id").and_then(|v| v.as_str()) == Some(model_id)).then_some(bytes)
}

/// 可写性检查不能覆盖用户已有的同名文件。
fn probe_writable_dir(dir: &Path) -> Result<(), String> {
    let probe = dir.join(format!(".sayit-write-{}", uuid::Uuid::new_v4()));
    std::fs::File::create_new(&probe).map_err(|e| format!("Directory is not writable: {e}"))?;
    std::fs::remove_file(probe).map_err(|e| format!("Failed to remove write probe: {e}"))
}

/// 目录可能是整个盘符。只按内置清单取文件，不枚举用户的目录树。
fn migrate_builtin_models(from: &Path, to: &Path) -> Result<(), String> {
    use std::fs;
    use std::io::ErrorKind;

    let plain_dir = |path: &Path| {
        fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !is_link_or_junction(&m))
    };
    if !plain_dir(from) {
        return Ok(());
    }
    if !plain_dir(to) {
        return Err("Model directory must be a real directory, not a link or junction".into());
    }
    for model in catalog::get_available_models() {
        let src = from.join(&model.id);
        let dst = to.join(&model.id);
        if !is_plain_file_name(&model.id) || to.starts_with(&src) || !plain_dir(&src) {
            continue;
        }
        let Some(meta) = read_matching_meta(&src, &model.id) else { continue };
        // 与 list_downloaded_models 使用同一份文件清单。跳过残缺模型及链接。
        let Some(source) = model.sources.first() else { continue };
        if source.files.is_empty() || !source.files.iter().all(|f| {
            is_plain_file_name(&f.name) && fs::symlink_metadata(src.join(&f.name))
                .is_ok_and(|m| m.is_file() && !is_link_or_junction(&m))
        }) {
            continue;
        }
        match fs::symlink_metadata(&dst) {
            Ok(_) => continue,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(format!("Failed to inspect model destination: {e}")),
        }
        // 复制完成后才让模型出现在清单中。失败只清理本次新建的临时目录。
        let staging = to.join(format!(".sayit-copy-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&staging).map_err(|e| format!("Failed to stage model: {e}"))?;
        let result = (|| -> std::io::Result<()> {
            for file in &source.files {
                let mut input = fs::File::open(src.join(&file.name))?;
                let mut output = fs::File::create_new(staging.join(&file.name))?;
                std::io::copy(&mut input, &mut output)?;
            }
            fs::File::create_new(staging.join(META_FILE_NAME))?.write_all(&meta)?;
            fs::rename(&staging, &dst)
        })();
        if let Err(e) = result {
            let _ = fs::remove_dir_all(&staging);
            return Err(format!("Failed to copy model {}: {e}", model.id));
        }
    }
    Ok(())
}

/// 设置模型存储位置。
/// - `dir`：新目录（绝对路径）；传 None 或空串 = 恢复默认路径。
/// - `move_existing`：为 true 时把旧目录下已下载的内置模型安全复制到新目录（保留原件）。
///
/// 会校验新目录可创建且可写；随后更新进程内生效路径并持久化到设置，
/// 使重启后仍生效（main.rs 启动时会读取 `localAsr.modelsDir`）。
#[tauri::command]
pub async fn set_models_dir(
    storage: tauri::State<'_, Storage>,
    dir: Option<String>,
    move_existing: bool,
) -> Result<String, String> {
    let trimmed = dir
        .as_deref()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let _storage_lease = downloader::acquire_model_storage()?;
    let old_dir = downloader::models_dir();
    let new_dir = match &trimmed {
        Some(d) => std::path::PathBuf::from(d),
        None => downloader::default_models_dir(),
    };

    if !new_dir.is_absolute() {
        return Err("Model directory must be an absolute path".into());
    }

    // 目标与当前一致：仅确保持久化的设置与之同步，不做迁移。
    if new_dir != old_dir {
        let old_for_task = old_dir.clone();
        let new_for_task = new_dir.clone();
        // fs 操作（可能是跨盘大文件复制）放到阻塞线程池，避免占用异步运行时线程。
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            std::fs::create_dir_all(&new_for_task)
                .map_err(|e| format!("Failed to create directory: {}", e))?;
            let new_meta = std::fs::symlink_metadata(&new_for_task)
                .map_err(|e| format!("Failed to inspect directory: {}", e))?;
            if is_link_or_junction(&new_meta) || !new_meta.is_dir() {
                return Err("Model directory must be a real directory, not a link or junction".into());
            }
            probe_writable_dir(&new_for_task)?;
            if move_existing {
                migrate_builtin_models(&old_for_task, &new_for_task)?;
            }
            Ok(())
        })
        .await
        .map_err(|e| format!("Model migration task failed: {}", e))??;
    }

    // 持久化（重启后由 main.rs 读回）。恢复默认时存空串。
    let value = match &trimmed {
        Some(d) => serde_json::json!(d),
        None => serde_json::json!(""),
    };
    storage
        .set("localAsr.modelsDir", &value)
        .map_err(|e| format!("Failed to save setting: {}", e))?;

    // 持久化成功后才切换运行时目录，避免保存失败时仍向新路径写入。
    downloader::set_custom_models_dir(trimmed.map(|_| new_dir.clone()));
    Ok(new_dir.to_string_lossy().to_string())
}

/// 打开指定模型的存储目录（不存在则创建）
#[tauri::command]
pub fn open_model_folder(model_id: String) -> Result<String, String> {
    let dir = downloader::checked_model_dir(&model_id)?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("Failed to create directory: {}", e))?;
    let path = dir.to_string_lossy().to_string();
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer").arg(&path).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(&path).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(&path).spawn();
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "sayit-registry-{}-{}-{}",
                tag,
                std::process::id(),
                uuid::Uuid::new_v4()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn first_two_models() -> (catalog::ModelInfo, String, catalog::ModelInfo, String) {
        let models = catalog::get_available_models();
        let first = models[0].clone();
        let first_file = first.sources[0].files[0].name.clone();
        let second = models[1].clone();
        let second_file = second.sources[0].files[0].name.clone();
        (first, first_file, second, second_file)
    }

    fn write_model(dir: &Path, model: &catalog::ModelInfo, file: &str, content: &[u8]) {
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join(META_FILE_NAME),
            serde_json::json!({ "id": model.id }).to_string(),
        )
        .unwrap();
        fs::write(dir.join(file), content).unwrap();
    }

    #[test]
    fn deleting_model_keeps_unrelated_files() {
        let temp = TempDir::new("delete");
        let (model, name, _, _) = first_two_models();
        let dir = temp.path().join(&model.id);
        write_model(&dir, &model, &name, b"weights");
        fs::write(dir.join("personal.txt"), b"keep").unwrap();
        delete_builtin_files(&dir, &model).unwrap();
        assert_eq!(fs::read(dir.join("personal.txt")).unwrap(), b"keep");
        assert!(!dir.join(name).exists());
        assert!(!dir.join(META_FILE_NAME).exists());
    }

    #[test]
    fn migration_from_mixed_root_to_subdir_keeps_personal_files() {
        let temp = TempDir::new("mixed-root");
        let old = temp.path().join("old-root");
        let new = old.join("nested").join("models");
        fs::create_dir_all(&new).unwrap();
        let (model, known_file, _, _) = first_two_models();

        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("personal.txt"), b"personal").unwrap();
        fs::create_dir_all(old.join("photos")).unwrap();
        fs::write(old.join("photos/pic.txt"), b"pic").unwrap();
        fs::write(old.join("custom.gguf"), b"GGUFcustom").unwrap();

        let src_model = old.join(&model.id);
        write_model(&src_model, &model, &known_file, b"weights");
        fs::write(src_model.join("extra.txt"), b"private-extra").unwrap();
        fs::create_dir_all(src_model.join("sub")).unwrap();
        fs::write(src_model.join("sub/nested.bin"), b"nested").unwrap();

        migrate_builtin_models(&old, &new).unwrap();

        assert_eq!(fs::read(old.join("personal.txt")).unwrap(), b"personal".to_vec());
        assert!(old.join("photos/pic.txt").exists());
        assert!(old.join("custom.gguf").exists());
        assert!(!new.join("personal.txt").exists());
        assert!(!new.join("photos").exists());
        assert!(!new.join("custom.gguf").exists());
        assert!(!new.join("nested").exists());

        let dst_model = new.join(&model.id);
        assert_eq!(fs::read(dst_model.join(&known_file)).unwrap(), b"weights".to_vec());
        assert_eq!(
            fs::read(dst_model.join(META_FILE_NAME)).unwrap(),
            fs::read(src_model.join(META_FILE_NAME)).unwrap()
        );
        assert!(!dst_model.join("extra.txt").exists());
        assert!(!dst_model.join("sub").exists());
        assert!(src_model.join(&known_file).exists());
        assert!(src_model.join("extra.txt").exists());
    }

    #[cfg(windows)]
    #[test]
    fn locked_weights_fail_cleanly_and_can_be_retried() {
        use std::os::windows::fs::OpenOptionsExt;
        let temp = TempDir::new("locked");
        let (model, name, _, _) = first_two_models();
        let src = temp.path().join(&model.id);
        let dst = temp.path().join("new");
        fs::create_dir(&dst).unwrap();
        write_model(&src, &model, &name, b"weights");
        let lock = fs::OpenOptions::new().read(true).share_mode(0)
            .open(src.join(&name)).unwrap();
        assert!(migrate_builtin_models(temp.path(), &dst).is_err());
        assert_eq!(fs::read_dir(&dst).unwrap().count(), 0);
        drop(lock);
        migrate_builtin_models(temp.path(), &dst).unwrap();
        assert_eq!(fs::read(dst.join(&model.id).join(&name)).unwrap(), b"weights");
        assert_eq!(fs::read(src.join(&name)).unwrap(), b"weights");
    }

    #[test]
    fn migration_requires_matching_meta_and_never_overwrites_target() {
        let temp = TempDir::new("no-overwrite");
        let old = temp.path().join("old");
        let new = temp.path().join("new");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&new).unwrap();
        let (first, first_file, second, second_file) = first_two_models();

        let mismatched = old.join(&first.id);
        fs::create_dir_all(&mismatched).unwrap();
        fs::write(mismatched.join(META_FILE_NAME), r#"{"id":"not-this-model"}"#).unwrap();
        fs::write(mismatched.join(&first_file), b"should-not-copy").unwrap();

        let arbitrary = old.join("my-personal-model");
        fs::create_dir_all(&arbitrary).unwrap();
        fs::write(arbitrary.join(META_FILE_NAME), r#"{"id":"my-personal-model"}"#).unwrap();
        fs::write(arbitrary.join("weights.gguf"), b"mine").unwrap();

        let existing = new.join(&second.id);
        fs::create_dir_all(&existing).unwrap();
        fs::write(existing.join(&second_file), b"existing-weights").unwrap();
        write_model(&old.join(&second.id), &second, &second_file, b"new-weights");

        migrate_builtin_models(&old, &new).unwrap();

        assert!(!new.join(&first.id).exists());
        assert!(!new.join("my-personal-model").exists());
        assert_eq!(fs::read(existing.join(&second_file)).unwrap(), b"existing-weights".to_vec());
        assert!(!existing.join(META_FILE_NAME).exists());
        assert_eq!(fs::read(old.join(&second.id).join(&second_file)).unwrap(), b"new-weights".to_vec());
    }

    #[test]
    fn write_probe_does_not_overwrite_existing_files() {
        let temp = TempDir::new("probe");
        let sentinel = temp.path().join(".sayit_write_test");
        fs::write(&sentinel, b"precious").unwrap();

        probe_writable_dir(temp.path()).unwrap();

        assert_eq!(fs::read(&sentinel).unwrap(), b"precious".to_vec());
        let entries: Vec<_> = fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec![".sayit_write_test".to_string()]);
    }

    #[cfg(unix)]
    fn make_file_link(src: &Path, dst: &Path) -> bool {
        std::os::unix::fs::symlink(src, dst).is_ok()
    }

    #[cfg(unix)]
    fn make_dir_link(src: &Path, dst: &Path) -> bool {
        std::os::unix::fs::symlink(src, dst).is_ok()
    }

    #[cfg(windows)]
    fn make_file_link(src: &Path, dst: &Path) -> bool {
        std::os::windows::fs::symlink_file(src, dst).is_ok()
    }

    #[cfg(windows)]
    fn make_dir_link(src: &Path, dst: &Path) -> bool {
        if std::os::windows::fs::symlink_dir(src, dst).is_ok() {
            return true;
        }
        std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(dst)
            .arg(src)
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
    }

    #[test]
    fn migration_does_not_follow_links_or_junctions() {
        let temp = TempDir::new("links");
        let old = temp.path().join("old");
        let new = temp.path().join("new");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&new).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let (linked_dir_model, linked_dir_file, linked_file_model, linked_file_name) = first_two_models();

        write_model(&outside, &linked_dir_model, &linked_dir_file, b"outside");
        let dir_linked = make_dir_link(&outside, &old.join(&linked_dir_model.id));

        let real_model = old.join(&linked_file_model.id);
        fs::create_dir_all(&real_model).unwrap();
        fs::write(
            real_model.join(META_FILE_NAME),
            serde_json::json!({ "id": linked_file_model.id }).to_string(),
        )
        .unwrap();
        let outside_file = outside.join("outside-known-file.gguf");
        fs::write(&outside_file, b"outside-file").unwrap();
        let file_linked = make_file_link(&outside_file, &real_model.join(&linked_file_name));

        migrate_builtin_models(&old, &new).unwrap();

        assert!(!new.join(&linked_dir_model.id).exists());
        assert!(!new.join(&linked_file_model.id).exists());
        assert_eq!(fs::read(&outside_file).unwrap(), b"outside-file".to_vec());
        if !dir_linked && !file_linked {
            eprintln!("skipped link assertions: platform could not create links");
        }
    }
}
