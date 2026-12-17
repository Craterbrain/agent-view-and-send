//! Authenticated HTTP/1 multipart input. Hyper handles body framing. Stage
//! complete files inside the pinned destination before making names visible.
use super::{Server, Wire};
use futures_util::StreamExt;
use http_body_util::{BodyExt, Full};
use hyper::{
    Request, Response, StatusCode,
    body::{Bytes, Incoming},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use multer::{Constraints, Multipart, SizeLimit};
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    io,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tempfile::{NamedTempFile, TempPath};
use tokio::io::AsyncWriteExt;

fn filename(raw: &str) -> String {
    let leaf = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let name: String = leaf
        .trim()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || "_.- ()[]+,&'’".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    let clean = name.trim_start_matches('.').trim();
    if clean.is_empty() {
        return "file".into();
    }
    let mut result = String::new();
    for ch in clean.chars().take(180) {
        if result.len() + ch.len_utf8() > 240 {
            break;
        }
        result.push(ch)
    }
    result
}

fn publish(mut temp: TempPath, dir: &Path, name: &str) -> io::Result<String> {
    let p = Path::new(name);
    let stem = p.file_stem().unwrap_or_default().to_string_lossy();
    let ext = p
        .extension()
        .map(|s| format!(".{}", s.to_string_lossy()))
        .unwrap_or_default();
    for i in 1..=10000 {
        let dest = if i == 1 {
            name.to_owned()
        } else {
            format!("{stem} ({i}){ext}")
        };
        match temp.persist_noclobber(dir.join(&dest)) {
            Ok(()) => return Ok(dest),
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => temp = e.path,
            Err(e) => return Err(e.error),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

fn invalid(e: multer::Error) -> StatusCode {
    match e {
        multer::Error::FieldSizeExceeded { .. } | multer::Error::StreamSizeExceeded { .. } => {
            StatusCode::PAYLOAD_TOO_LARGE
        }
        _ => StatusCode::BAD_REQUEST,
    }
}

async fn save(req: Request<Incoming>, server: &Server, code: bool) -> Result<Value, StatusCode> {
    let bad = StatusCode::BAD_REQUEST;
    let disk = StatusCode::INSUFFICIENT_STORAGE;
    let content = req
        .headers()
        .get("content-type")
        .and_then(|h| h.to_str().ok())
        .ok_or(bad)?;
    let boundary = multer::parse_boundary(content).map_err(invalid)?;
    if boundary.is_empty() || boundary.len() > 70 {
        return Err(bad);
    }
    let (folder, fd) = if code {
        ("code-inbox", &server.code_inbox)
    } else {
        ("inbox", &server.inbox)
    };
    let dir = PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()));
    let limits = Constraints::new().allowed_fields(vec!["files"]).size_limit(
        SizeLimit::new()
            .per_field(server.limit)
            .whole_stream(server.limit.saturating_mul(64).saturating_add(1 << 20)),
    );
    // Also bound preamble and part headers if no file data can be consumed.
    let buffered = Arc::new(AtomicUsize::new(0));
    let counter = buffered.clone();
    let body = req.into_body().into_data_stream().map(move |chunk| {
        let data = chunk.map_err(io::Error::other)?;
        if counter.fetch_add(data.len(), Ordering::Relaxed) + data.len() > 512 << 10 {
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
        Ok(data)
    });
    let mut form = Multipart::with_constraints(body, boundary, limits);
    let mut pending = Vec::new();
    while let Some(mut field) = form.next_field().await.map_err(invalid)? {
        if field.name() != Some("files") || pending.len() >= 64 {
            return Err(bad);
        }
        let name = filename(field.file_name().ok_or(bad)?);
        let (file, temp) = NamedTempFile::new_in(&dir).map_err(|_| disk)?.into_parts();
        let mut file = tokio::fs::File::from_std(file);
        while let Some(data) = field.chunk().await.map_err(invalid)? {
            file.write_all(&data).await.map_err(|_| disk)?;
            buffered.fetch_sub(data.len(), Ordering::Relaxed);
        }
        file.flush().await.map_err(|_| disk)?;
        pending.push((temp, name));
    }
    if pending.is_empty() {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let mut saved = Vec::new();
    let mut paths = Vec::new();
    for (temp, name) in pending {
        let dest = publish(temp, &dir, &name).map_err(|_| disk)?;
        paths.push(server.root.join(folder).join(&dest));
        saved.push(dest);
    }
    Ok(json!({"saved":saved,"paths":paths}))
}

pub async fn receive(stream: impl Wire, server: Arc<Server>, code: bool) -> io::Result<()> {
    let service = service_fn(move |req| {
        let server = server.clone();
        async move {
            let (status, body) = match save(req, &server, code).await {
                Ok(value) => (StatusCode::OK, value),
                Err(status) => (
                    status,
                    json!({"detail":status.canonical_reason().unwrap_or("Upload failed")}),
                ),
            };
            let mut response = Response::new(Full::new(Bytes::from(body.to_string())));
            *response.status_mut() = status;
            response
                .headers_mut()
                .insert("content-type", "application/json".parse().unwrap());
            response
                .headers_mut()
                .insert("cache-control", "no-store".parse().unwrap());
            Ok::<_, Infallible>(response)
        }
    });
    http1::Builder::new()
        .keep_alive(false)
        .max_buf_size(65536)
        .serve_connection(TokioIo::new(stream), service)
        .await
        .map_err(io::Error::other)
}
