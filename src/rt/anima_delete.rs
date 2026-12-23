//! v1 `DELETE /api/animas/{name}` and `core/anima/admin.py::delete_anima_files`.
use crate::rt::settings_store::python_os_error;
use axum::response::{IntoResponse, Response};
use serde_json::Value;
use std::io;
use std::path::{Path, PathBuf};

pub(crate) struct DeleteResult {
    pub deleted: bool,
    pub archive_path: Option<PathBuf>,
    pub supervisor_references: Vec<String>,
    pub error: Option<String>,
}

/// v1 `_validate_anima_name` (`server/routes/animas.py`): only path separators and `..`.
pub(crate) fn invalid_name(name: &str) -> bool {
    name.contains("..") || name.contains('/') || name.contains('\\')
}

/// Parse FastAPI's `archive: bool = True` query parameter.
pub(crate) fn archive_from_query(raw_query: Option<&str>) -> Result<bool, Response> {
    let params = crate::web::raw_query_params(raw_query);
    let Some(raw) = params.get("archive") else {
        return Ok(true);
    };
    match crate::rt::internal_api::validation::query_bool_result(Some(raw), "archive") {
        Ok(value) => Ok(value),
        Err(errors) => Err((
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            axum::Json(crate::rt::internal_api::validation::validation_body(errors)),
        )
            .into_response()),
    }
}

pub(crate) async fn anima_on_disk(data_dir: &Path, name: &str) -> bool {
    let anima_dir = data_dir.join("animas").join(name);
    tokio::task::spawn_blocking(move || {
        anima_dir.is_dir() && anima_dir.join("IDENTITY.md").is_file()
    })
    .await
    .unwrap_or(false)
}

fn now_jst_timestamp() -> String {
    let offset = chrono::FixedOffset::east_opt(9 * 3600).expect("valid JST offset");
    chrono::Utc::now()
        .with_timezone(&offset)
        .format("%Y%m%d_%H%M%S")
        .to_string()
}

fn sorted_entries(dir: &Path) -> io::Result<Vec<std::fs::DirEntry>> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    Ok(entries)
}

fn zip_dir(src: &Path, zip_path: &Path) -> Result<(), String> {
    let file = std::fs::File::create(zip_path).map_err(|err| python_os_error(&err, zip_path))?;
    let mut writer = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    let dir_options = zip::write::SimpleFileOptions::default();
    fn add_tree(
        dir: &Path,
        arc_prefix: &str,
        writer: &mut zip::ZipWriter<std::fs::File>,
        options: zip::write::SimpleFileOptions,
        dir_options: zip::write::SimpleFileOptions,
    ) -> Result<(), String> {
        let entries = sorted_entries(dir).map_err(|err| python_os_error(&err, dir))?;
        // Python's `shutil._make_zipfile` writes directories at each level before files.
        for entry in &entries {
            if entry.path().is_dir() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let arc = if arc_prefix.is_empty() {
                    name
                } else {
                    format!("{arc_prefix}/{name}")
                };
                writer
                    .add_directory(format!("{arc}/"), dir_options)
                    .map_err(|err| err.to_string())?;
            }
        }
        for entry in &entries {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let arc = if arc_prefix.is_empty() {
                name
            } else {
                format!("{arc_prefix}/{name}")
            };
            if path.is_dir() {
                add_tree(&path, &arc, writer, options, dir_options)?;
            } else if path.is_file() {
                writer
                    .start_file(arc, options)
                    .map_err(|err| err.to_string())?;
                let mut input =
                    std::fs::File::open(&path).map_err(|err| python_os_error(&err, &path))?;
                io::copy(&mut input, writer).map_err(|err| err.to_string())?;
            }
        }
        Ok(())
    }
    add_tree(src, "", &mut writer, options, dir_options)?;
    writer.finish().map_err(|err| err.to_string())?;
    Ok(())
}

/// v1 `_read_supervisor_references`: other animas whose status.json names the deleted anima.
fn read_supervisor_references(animas_dir: &Path, deleted_name: &str) -> Vec<String> {
    let mut references = Vec::new();
    let Ok(entries) = std::fs::read_dir(animas_dir) else {
        return references;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if dir == animas_dir.join(deleted_name) || !dir.is_dir() {
            continue;
        }
        let status_path = dir.join("status.json");
        let Ok(text) = std::fs::read_to_string(&status_path) else {
            continue;
        };
        let Ok(Value::Object(status)) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if status.get("supervisor").and_then(Value::as_str) == Some(deleted_name) {
            references.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    references
}

fn unregister_from_config(data_dir: &Path, name: &str) -> Result<(), String> {
    let config_path = data_dir.join("config.json");
    if !config_path.exists() {
        return Ok(());
    }
    crate::rt::config::update_config_at(&config_path, |config| {
        config.animas.shift_remove(name);
        Ok(())
    })
    .map(|_| ())
    .map_err(|err| format!("{err}"))
}

fn delete_files_blocking(data_dir: &Path, name: &str, archive: bool) -> DeleteResult {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
    {
        return DeleteResult {
            deleted: false,
            archive_path: None,
            supervisor_references: Vec::new(),
            error: Some(format!(
                "Invalid anima name: {}",
                crate::web_channels::py_repr(name)
            )),
        };
    }
    let animas_dir = data_dir.join("animas");
    let anima_dir = animas_dir.join(name);
    let mut archive_path: Option<PathBuf> = None;
    if archive {
        let result = (|| -> Result<PathBuf, String> {
            let archive_dir = data_dir.join("archive");
            std::fs::create_dir_all(&archive_dir)
                .map_err(|err| python_os_error(&err, &archive_dir))?;
            let timestamp = now_jst_timestamp();
            let path = archive_dir.join(format!("{name}_{timestamp}.zip"));
            zip_dir(&anima_dir, &path)?;
            Ok(path)
        })();
        match result {
            Ok(path) => archive_path = Some(path),
            Err(error) => {
                return DeleteResult {
                    deleted: false,
                    archive_path: None,
                    supervisor_references: Vec::new(),
                    error: Some(error),
                };
            }
        }
    }
    if let Err(err) = std::fs::remove_dir_all(&anima_dir) {
        return DeleteResult {
            deleted: false,
            archive_path,
            supervisor_references: Vec::new(),
            error: Some(python_os_error(&err, &anima_dir)),
        };
    }
    let follow_up = (|| -> Result<Vec<String>, String> {
        unregister_from_config(data_dir, name)?;
        Ok(read_supervisor_references(&animas_dir, name))
    })();
    match follow_up {
        Ok(supervisor_references) => DeleteResult {
            deleted: true,
            archive_path,
            supervisor_references,
            error: None,
        },
        Err(error) => DeleteResult {
            deleted: true,
            archive_path,
            supervisor_references: Vec::new(),
            error: Some(error),
        },
    }
}

/// v1 `delete_anima_files`; blocking work always runs on `spawn_blocking`.
pub(crate) async fn delete_anima_files(data_dir: &Path, name: &str, archive: bool) -> DeleteResult {
    let data_dir = data_dir.to_path_buf();
    let name = name.to_string();
    match tokio::task::spawn_blocking(move || delete_files_blocking(&data_dir, &name, archive))
        .await
    {
        Ok(result) => result,
        Err(err) => DeleteResult {
            deleted: false,
            archive_path: None,
            supervisor_references: Vec::new(),
            error: Some(err.to_string()),
        },
    }
}

pub(crate) fn success_response(name: &str, result: &DeleteResult) -> Response {
    let body = serde_json::json!({
        "status": "deleted",
        "name": name,
        "archive_path": result.archive_path.as_ref().map(|p| p.to_string_lossy().into_owned()),
        "supervisor_warnings": result.supervisor_references.iter().map(|other| {
            format!("Anima '{other}' has deleted anima '{name}' as supervisor")
        }).collect::<Vec<_>>(),
    });
    axum::Json(body).into_response()
}

pub(crate) fn error_response(name: &str, error: &str) -> Response {
    (
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        axum::Json(serde_json::json!({
            "detail": format!("Failed to delete anima '{name}': {error}")
        })),
    )
        .into_response()
}

/// Preview-server DELETE handler (read-only preview is refused by the auth guard).
pub(crate) async fn preview_delete(root: &Path, name: &str, raw_query: Option<&str>) -> Response {
    if crate::web::has_encoded_slash(&[name]) {
        return crate::web::route_not_found().into_response();
    }
    let archive = match archive_from_query(raw_query) {
        Ok(value) => value,
        Err(response) => return response,
    };
    if invalid_name(name) {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({"detail": "Invalid anima name"})),
        )
            .into_response();
    }
    if !anima_on_disk(root, name).await {
        return (
            axum::http::StatusCode::NOT_FOUND,
            axum::Json(serde_json::json!({"detail": format!("Anima not found: {name}")})),
        )
            .into_response();
    }
    let result = delete_anima_files(root, name, archive).await;
    if let Some(error) = &result.error {
        return error_response(name, error);
    }
    success_response(name, &result)
}
