use std::{io, ops::Range, sync::Arc, time::Duration};

use aws_sdk_s3::{
    Client,
    config::{
        ConfigBag, Intercept, Region, RequestChecksumCalculation, RuntimeComponents,
        StalledStreamProtectionConfig, interceptors::BeforeDeserializationInterceptorContextRef,
        retry::RetryConfig, timeout::TimeoutConfig,
    },
    error::{ProvideErrorMetadata, SdkError},
    operation::{
        abort_multipart_upload::builders::AbortMultipartUploadFluentBuilder,
        head_object::HeadObjectOutput,
    },
    primitives::{ByteStream, SdkBody},
    types::{CompletedMultipartUpload, CompletedPart},
};
use axum::body::{Body, Bytes};
use futures_util::{StreamExt, TryStreamExt, stream};
use tokio::{
    sync::{OnceCell, Semaphore, watch},
    time::{Instant, sleep, timeout, timeout_at},
};
use tracing::{Dispatch, instrument::WithSubscriber, warn};
use uuid::Uuid;

use super::{
    circuit::{Attempt, Circuit},
    coordination::Object,
};
use crate::{
    cache::{CacheKey, Kind, Source},
    config::HaConfig,
};

const FIRST: Duration = Duration::from_secs(5);
const COMPLETE: Duration = Duration::from_secs(12);
const COMPLETE_BUDGET: Duration = Duration::from_secs(30);
const IDLE: Duration = Duration::from_secs(30);
const CHUNK: u64 = 256 * 1024;
const PART: u64 = 8 * 1024 * 1024;
const MAX_PART: u64 = 5 * 1024 * 1024 * 1024;
const MAX_PARTS: u64 = 10_000;
const PARALLEL_PARTS: usize = 3;
static UPLOADS: Semaphore = Semaphore::const_new(8);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum StoreError {
    Missing,
    Source,
    Timeout,
    Transport,
    Http(u16),
    InvalidResponse,
    Unconfirmed,
    Open,
}

impl StoreError {
    fn sdk<E>(error: SdkError<E>) -> Self {
        match error {
            SdkError::TimeoutError(_) => Self::Timeout,
            SdkError::DispatchFailure(failure) if failure.is_timeout() => Self::Timeout,
            SdkError::DispatchFailure(failure) if failure.is_user() => Self::Source,
            _ => match error.raw_response() {
                Some(response) if !response.status().is_success() => {
                    Self::Http(response.status().as_u16())
                }
                Some(_) => Self::InvalidResponse,
                None => Self::Transport,
            },
        }
    }

    pub(super) fn report(self, operation: &'static str, id: Uuid, started: Instant) {
        let reason = match self {
            Self::Missing | Self::Open => return,
            Self::Source => "upload_source",
            Self::Transport => "s3_transport",
            Self::Timeout => "s3_timeout",
            Self::Http(_) => "s3_http",
            Self::InvalidResponse => "s3_invalid_response",
            Self::Unconfirmed => "s3_complete_unconfirmed",
        };
        let status = if let Self::Http(code) = self {
            Some(code)
        } else {
            None
        };
        warn!(operation, reason, status, object_id = %id, elapsed_ms = started.elapsed().as_millis(), "cache storage operation failed");
    }
}

pub(super) struct Store {
    pub(super) bucket: String,
    pub(super) prefix: String,
    region: Region,
    endpoint: Option<String>,
    path_style: bool,
    client: OnceCell<Client>,
    reads: Arc<Circuit>,
    writes: Arc<Circuit>,
}

async fn first<T>(request: impl Future<Output = T>) -> Result<T, StoreError> {
    timeout(FIRST, request.with_subscriber(Dispatch::none()))
        .await
        .map_err(|_| StoreError::Timeout)
}

#[derive(Debug)]
struct ExpectStatus(u16);

impl Intercept for ExpectStatus {
    fn name(&self) -> &'static str {
        "ExpectStatus"
    }

    fn read_after_transmit(
        &self,
        context: &BeforeDeserializationInterceptorContextRef<'_>,
        _: &RuntimeComponents,
        _: &mut ConfigBag,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let status = context.response().status();
        if status.is_success() && status.as_u16() != self.0 {
            return Err("unexpected S3 response status".into());
        }
        Ok(())
    }
}

impl Store {
    pub(super) fn new(config: &HaConfig) -> Self {
        Self {
            bucket: config.bucket.clone(),
            prefix: config.prefix.clone(),
            region: Region::new(config.region.clone()),
            endpoint: config.endpoint.clone(),
            path_style: config.path_style,
            client: OnceCell::new(),
            reads: Circuit::new("s3_read"),
            writes: Circuit::new("s3_write"),
        }
    }

    pub(super) async fn client(&self) -> Result<&Client, StoreError> {
        first(self.client.get_or_init(|| async {
            let shared = aws_config::defaults(aws_config::BehaviorVersion::latest())
                .region(self.region.clone())
                .retry_config(RetryConfig::disabled())
                .timeout_config(TimeoutConfig::builder().connect_timeout(FIRST).build())
                .load()
                .await;
            let mut builder = aws_sdk_s3::config::Builder::from(&shared)
                .force_path_style(self.path_style)
                .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
                .stalled_stream_protection(
                    StalledStreamProtectionConfig::enabled()
                        .grace_period(IDLE)
                        .build(),
                );
            if let Some(endpoint) = &self.endpoint {
                builder = builder.endpoint_url(endpoint);
            }
            Client::from_conf(builder.build())
        }))
        .await
    }

    pub(super) fn path(&self, key: &CacheKey, id: Uuid) -> String {
        let directory = match key.kind {
            Kind::Blob => "blobs",
            Kind::Manifest => "manifests",
        };
        format!("{}{directory}/sha256/{}/{id}", self.prefix, key.hex)
    }

    pub(super) fn read_paused(&self) -> bool {
        self.reads.blocked()
    }

    pub(super) fn fill_paused(&self) -> bool {
        self.read_paused() || self.writes.blocked()
    }

    pub(super) async fn get(
        &self,
        object: &Object,
        range: Option<Range<u64>>,
    ) -> Result<Body, StoreError> {
        let attempt = self.reads.admit().ok_or(StoreError::Open)?;
        let started = Instant::now();
        match self.open(object, range).await {
            Ok((body, length)) => Ok(observed_body(body, length, attempt, object.id, started)),
            Err(error) => {
                attempt.finish(error == StoreError::Missing);
                error.report("get", object.id, started);
                Err(error)
            }
        }
    }

    async fn open(
        &self,
        object: &Object,
        range: Option<Range<u64>>,
    ) -> Result<(ByteStream, u64), StoreError> {
        let read = Read::new(object.len, range)?;
        let response = first(async {
            self.client()
                .await?
                .get_object()
                .bucket(&self.bucket)
                .key(self.path(&object.key, object.id))
                .set_range(read.range.clone())
                .customize()
                .interceptor(ExpectStatus(if read.range.is_some() { 206 } else { 200 }))
                .send()
                .await
                .map_err(|error| {
                    if error
                        .raw_response()
                        .is_some_and(|raw| raw.status().as_u16() == 404)
                        && error
                            .as_service_error()
                            .is_some_and(|err| err.is_no_such_key())
                    {
                        StoreError::Missing
                    } else {
                        StoreError::sdk(error)
                    }
                })
        })
        .await??;
        read.check(response.content_length(), response.content_range())?;
        Ok((response.body, read.length))
    }

    pub(super) async fn delete(&self, key: &CacheKey, id: Uuid) -> Result<(), StoreError> {
        first(
            self.client()
                .await?
                .delete_object()
                .bucket(&self.bucket)
                .key(self.path(key, id))
                .send(),
        )
        .await?
        .map(|_| ())
        .or_else(|error| {
            if error.as_service_error().and_then(|err| err.code()) == Some("NoSuchKey") {
                Ok(())
            } else {
                Err(StoreError::sdk(error))
            }
        })
    }

    async fn write(
        &self,
        operation: &'static str,
        id: Uuid,
        work: impl Future<Output = Result<(), StoreError>>,
    ) -> Result<(), StoreError> {
        let attempt = self.writes.admit().ok_or(StoreError::Open)?;
        let started = Instant::now();
        let result = work.await;
        if result != Err(StoreError::Source) {
            attempt.finish(result.is_ok());
        }
        if let Err(error) = result {
            error.report(operation, id, started);
        }
        result
    }

    pub(super) async fn put(
        &self,
        object: &Object,
        body: Bytes,
        deadline: Instant,
    ) -> Result<(), StoreError> {
        self.write("put_manifest", object.id, async {
            if body.len() as u64 != object.len {
                return Err(StoreError::Source);
            }
            timeout_at(deadline, self.put_body(object, Payload::Memory(body)))
                .await
                .map_err(|_| StoreError::Timeout)?
        })
        .await
    }

    async fn put_body(&self, object: &Object, payload: Payload) -> Result<(), StoreError> {
        let request = self
            .client()
            .await?
            .put_object()
            .bucket(&self.bucket)
            .key(self.path(&object.key, object.id))
            .content_length(object.len as i64);
        transfer(payload, 0..object.len, |body| async move {
            request
                .body(body)
                .customize()
                .interceptor(ExpectStatus(200))
                .send()
                .await
                .map_err(StoreError::sdk)
        })
        .await?;
        Ok(())
    }

    pub(super) async fn upload(&self, object: &Object, source: Source) -> Result<(), StoreError> {
        self.write("upload_blob", object.id, self.upload_blob(object, source))
            .await
    }

    async fn upload_blob(&self, object: &Object, mut source: Source) -> Result<(), StoreError> {
        if source.len != object.len {
            return Err(StoreError::Source);
        }
        let size = part_size(object.len)?;
        source
            .wait_for(size.min(object.len))
            .await
            .map_err(|_| StoreError::Source)?;
        if object.len <= size {
            return self.put_body(object, Payload::File(source)).await;
        }

        let client = self.client().await?;
        let path = self.path(&object.key, object.id);
        let created = first(
            client
                .create_multipart_upload()
                .bucket(&self.bucket)
                .key(&path)
                .send(),
        )
        .await?
        .map_err(StoreError::sdk)?;
        let upload_id = created
            .upload_id()
            .filter(|id| !id.is_empty())
            .ok_or(StoreError::InvalidResponse)?;
        let mut guard = AbortGuard {
            id: object.id,
            request: Some(
                client
                    .abort_multipart_upload()
                    .bucket(&self.bucket)
                    .key(&path)
                    .upload_id(upload_id),
            ),
        };
        let result = self
            .multipart(client, &path, upload_id, source, size, &mut guard)
            .await;
        if let Some(cleanup) = guard.abort() {
            let _ = cleanup.await;
        }
        result
    }

    async fn multipart(
        &self,
        client: &Client,
        path: &str,
        upload_id: &str,
        mut source: Source,
        size: u64,
        guard: &mut AbortGuard,
    ) -> Result<(), StoreError> {
        let length = source.len;
        let reader = source.clone();
        let parts = stream::iter(0..length.div_ceil(size))
            .map(|index| {
                let mut source = reader.clone();
                async move {
                    let start = index * size;
                    let end = (start + size).min(length);
                    source.wait_for(end).await.map_err(|_| StoreError::Source)?;
                    let number = (index + 1) as i32;
                    let request = client
                        .upload_part()
                        .bucket(&self.bucket)
                        .key(path)
                        .upload_id(upload_id)
                        .part_number(number)
                        .content_length((end - start) as i64);
                    let part = transfer(Payload::File(source), start..end, |body| async move {
                        request
                            .body(body)
                            .customize()
                            .config_override(
                                aws_sdk_s3::config::Builder::new()
                                    .retry_config(RetryConfig::standard().with_max_attempts(2)),
                            )
                            .interceptor(ExpectStatus(200))
                            .send()
                            .await
                            .map_err(StoreError::sdk)
                    })
                    .await?;
                    let tag = part
                        .e_tag()
                        .filter(|tag| !tag.is_empty())
                        .ok_or(StoreError::InvalidResponse)?;
                    Ok::<_, StoreError>(
                        CompletedPart::builder()
                            .part_number(number)
                            .e_tag(tag)
                            .build(),
                    )
                }
            })
            .buffer_unordered(PARALLEL_PARTS)
            .try_collect::<Vec<_>>();
        let verified = async {
            source
                .wait_for(length)
                .await
                .map_err(|_| StoreError::Source)
        };
        let (mut parts, ()) = tokio::try_join!(parts, verified)?;
        parts.sort_unstable_by_key(CompletedPart::part_number);
        let upload = CompletedMultipartUpload::builder()
            .set_parts(Some(parts))
            .build();
        let request = client
            .complete_multipart_upload()
            .bucket(&self.bucket)
            .key(path)
            .upload_id(upload_id)
            .multipart_upload(upload)
            .customize()
            .interceptor(ExpectStatus(200))
            .send();
        let deadline = Instant::now() + COMPLETE_BUDGET;
        let abort = guard.request.take();
        let completed = timeout(COMPLETE, request.with_subscriber(Dispatch::none())).await;
        let result = match completed {
            Ok(Ok(result))
                if result.e_tag().is_some_and(|tag| !tag.is_empty())
                    && result.key().is_none_or(|key| key == path)
                    && result.bucket().is_none_or(|bucket| bucket == self.bucket) =>
            {
                Ok(())
            }
            Ok(Err(error))
                if error.raw_response().is_some_and(|raw| {
                    let status = raw.status().as_u16();
                    matches!(status, 400..=407 | 409..=499)
                        || (status == 200 && error.as_service_error().is_some())
                }) =>
            {
                Err(StoreError::sdk(error))
            }
            _ => {
                let Ok(Some(head)) = timeout_at(deadline, self.confirm(client, path)).await else {
                    return Err(StoreError::Unconfirmed);
                };
                Read::new(length, None)?.check(head.content_length(), head.content_range())
            }
        };
        if result.is_err() {
            guard.request = abort;
        }
        result
    }

    async fn confirm(&self, client: &Client, path: &str) -> Option<HeadObjectOutput> {
        for delay in [0, 1, 2] {
            if delay > 0 {
                sleep(Duration::from_secs(delay)).await;
            }
            let request = client
                .head_object()
                .bucket(&self.bucket)
                .key(path)
                .customize()
                .interceptor(ExpectStatus(200))
                .send();
            if let Ok(Ok(head)) = first(request).await {
                return Some(head);
            }
        }
        None
    }
}

struct AbortGuard {
    id: Uuid,
    request: Option<AbortMultipartUploadFluentBuilder>,
}

impl AbortGuard {
    fn abort(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let request = self.request.take()?;
        let id = self.id;
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        Some(runtime.spawn(async move {
            if !matches!(first(request.send()).await, Ok(Ok(_))) {
                warn!(object_id = %id, "failed to abort S3 multipart upload");
            }
        }))
    }
}

impl Drop for AbortGuard {
    fn drop(&mut self) {
        drop(self.abort());
    }
}

fn part_size(length: u64) -> Result<u64, StoreError> {
    let size = PART.max(length.div_ceil(MAX_PARTS));
    if size > MAX_PART {
        return Err(StoreError::Source);
    }
    Ok(size)
}

#[derive(Clone)]
enum Payload {
    Memory(Bytes),
    File(Source),
}

async fn transfer<Output, Request>(
    payload: Payload,
    range: Range<u64>,
    send: impl FnOnce(ByteStream) -> Request,
) -> Result<Output, StoreError>
where
    Request: Future<Output = Result<Output, StoreError>>,
{
    let _slot = UPLOADS.acquire().await.map_err(|_| StoreError::Source)?;
    let (progress, mut changes) = watch::channel((Instant::now() + FIRST, range.is_empty()));
    let body = if range.is_empty() {
        ByteStream::from(Bytes::new())
    } else {
        let clock = progress.clone();
        ByteStream::new(SdkBody::retryable(move || {
            clock.send_replace((Instant::now() + FIRST, false));
            let state = (payload.clone(), range.clone(), clock.clone());
            let chunks = stream::try_unfold(state, |(payload, mut range, clock)| async move {
                if range.is_empty() {
                    return Ok::<_, io::Error>(None);
                }
                let end = (range.start + CHUNK).min(range.end);
                let size = (end - range.start) as usize;
                let bytes = match &payload {
                    Payload::Memory(bytes) => bytes.slice(range.start as usize..end as usize),
                    Payload::File(source) => source.read_at(range.start, size).await?,
                };
                if bytes.len() != size {
                    return Err(io::Error::other("short S3 upload source"));
                }
                range.start = end;
                let done = range.is_empty();
                clock.send_replace((Instant::now() + if done { FIRST } else { IDLE }, done));
                Ok(Some((bytes, (payload, range, clock))))
            });
            SdkBody::from_body_1_x(reqwest::Body::wrap_stream(chunks))
        }))
    };
    let request = send(body).with_subscriber(Dispatch::none());
    tokio::pin!(request);
    loop {
        let (deadline, _) = *changes.borrow_and_update();
        tokio::select! {
            biased;
            _ = changes.changed() => continue,
            result = &mut request => {
                let output = result?;
                if !progress.borrow().1 {
                    return Err(StoreError::InvalidResponse);
                }
                return Ok(output);
            }
            _ = tokio::time::sleep_until(deadline) => return Err(StoreError::Timeout),
        }
    }
}

struct Read {
    range: Option<String>,
    content_range: Option<String>,
    length: u64,
}

impl Read {
    fn new(length: u64, range: Option<Range<u64>>) -> Result<Self, StoreError> {
        let Some(range) = range else {
            return Ok(Self {
                range: None,
                content_range: None,
                length,
            });
        };
        if range.is_empty() || range.end > length {
            return Err(StoreError::Source);
        }
        let span = format!("{}-{}", range.start, range.end - 1);
        Ok(Self {
            range: Some(format!("bytes={span}")),
            content_range: Some(format!("bytes {span}/{length}")),
            length: range.end - range.start,
        })
    }

    fn check(&self, length: Option<i64>, content_range: Option<&str>) -> Result<(), StoreError> {
        if length.and_then(|value| u64::try_from(value).ok()) != Some(self.length)
            || content_range != self.content_range.as_deref()
        {
            return Err(StoreError::InvalidResponse);
        }
        Ok(())
    }
}

async fn next_chunk(body: &mut ByteStream) -> io::Result<Option<Bytes>> {
    let next = async {
        loop {
            match body.try_next().await {
                Ok(Some(chunk)) if chunk.is_empty() => continue,
                Ok(chunk) => return Ok(chunk),
                Err(_) => return Err(io::Error::other("S3 response interrupted")),
            }
        }
    };
    timeout(IDLE, next.with_subscriber(Dispatch::none()))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "S3 response stalled"))?
}

async fn checked_chunk(body: &mut ByteStream, remaining: &mut u64) -> io::Result<Option<Bytes>> {
    let bytes = if *remaining == 0 {
        None
    } else {
        let chunk = next_chunk(body)
            .await?
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "short S3 response"))?;
        *remaining = remaining
            .checked_sub(chunk.len() as u64)
            .ok_or_else(|| io::Error::other("oversized S3 response"))?;
        Some(chunk)
    };
    if *remaining == 0 && next_chunk(body).await?.is_some() {
        return Err(io::Error::other("oversized S3 response"));
    }
    Ok(bytes)
}

// Only a verified EOF closes a half-open circuit. Client cancellation drops
// the attempt without counting a backend failure.
fn observed_body(
    body: ByteStream,
    length: u64,
    attempt: Attempt,
    id: Uuid,
    started: Instant,
) -> Body {
    Body::from_stream(stream::try_unfold(
        (body, length, Some(attempt)),
        move |(mut body, mut remaining, mut attempt)| async move {
            let Some(active) = attempt.take() else {
                return Ok::<_, io::Error>(None);
            };
            let result = checked_chunk(&mut body, &mut remaining).await;
            if remaining == 0 || result.is_err() {
                active.finish(result.is_ok());
            } else {
                attempt = Some(active);
            }
            let bytes = result.inspect_err(|error| {
                let reason = if error.kind() == io::ErrorKind::TimedOut {
                    "s3_body_timeout"
                } else {
                    "s3_body_interrupted"
                };
                warn!(operation = "get", reason, object_id = %id, elapsed_ms = started.elapsed().as_millis(), "cache storage operation failed");
            })?;
            Ok(bytes.map(|bytes| (bytes, (body, remaining, attempt))))
        },
    ))
}

#[cfg(test)]
mod tests {
    use axum::body::to_bytes;

    use super::*;

    fn checked_body(body: ByteStream, length: u64) -> Body {
        let circuit = Circuit::new("read");
        observed_body(
            body,
            length,
            circuit.admit().unwrap(),
            Uuid::nil(),
            Instant::now(),
        )
    }

    #[test]
    fn validate_partial_and_full_responses() {
        let read = Read::new(9, Some(2..9)).unwrap();
        assert_eq!(read.range.as_deref(), Some("bytes=2-8"));
        assert_eq!(read.check(Some(7), Some("bytes 2-8/9")), Ok(()));
        assert!(read.check(Some(7), Some("bytes 2-8/10")).is_err());
        assert!(read.check(Some(7), Some("bytes 1-7/9")).is_err());
        assert!(read.check(Some(7), None).is_err());
        assert!(read.check(Some(6), Some("bytes 2-8/9")).is_err());
        assert!(Read::new(9, Some(9..9)).is_err());
        assert!(Read::new(9, Some(0..10)).is_err());
        assert!(Read::new(0, Some(0..1)).is_err());
        let full = Read::new(0, None).unwrap();
        assert_eq!(full.check(Some(0), None), Ok(()));
        assert!(full.check(None, None).is_err());
        assert!(full.check(Some(-1), None).is_err());
        assert!(full.check(Some(0), Some("bytes */0")).is_err());
    }

    #[test]
    fn bound_part_count_and_size() {
        assert_eq!(part_size(PART * MAX_PARTS), Ok(PART));
        assert_eq!(part_size(PART * MAX_PARTS + 1), Ok(PART + 1));
        assert_eq!(part_size(MAX_PART * MAX_PARTS), Ok(MAX_PART));
        assert_eq!(part_size(MAX_PART * MAX_PARTS + 1), Err(StoreError::Source));
        assert_eq!(part_size(u64::MAX), Err(StoreError::Source));
    }

    #[tokio::test]
    async fn reject_truncated_oversized_and_interrupted_reads() {
        for length in [0, 2, 4] {
            let body = checked_body(ByteStream::from_static(b"abc"), length);
            assert!(to_bytes(body, 10).await.is_err());
        }
        let body = checked_body(ByteStream::from_static(b"abc"), 3);
        assert_eq!(to_bytes(body, 10).await.unwrap(), "abc");
        let chunks = stream::iter([
            Ok(Bytes::from_static(b"abc")),
            Err(io::Error::other("private upstream detail")),
        ]);
        let body = ByteStream::from_body_1_x(reqwest::Body::wrap_stream(chunks));
        let mut stream = checked_body(body, 3).into_data_stream();
        let error = stream.next().await.unwrap().unwrap_err();
        assert_eq!(error.to_string(), "S3 response interrupted");
    }

    #[tokio::test]
    async fn upload_replays_only_the_selected_region_in_bounded_chunks() {
        let end = CHUNK + 4;
        let mut data = vec![0; end as usize + 1];
        data[3] = 1;
        data[end as usize - 1] = 2;
        let result = transfer(Payload::Memory(data.into()), 3..end, |body| async move {
            let original = body.into_inner();
            let replay = original.try_clone().unwrap();
            for inner in [original, replay] {
                let mut stream = ByteStream::new(inner);
                let first = stream.try_next().await.unwrap().unwrap();
                assert_eq!(first.len() as u64, CHUNK);
                assert_eq!(first[0], 1);
                assert_eq!(stream.try_next().await.unwrap().unwrap().as_ref(), &[2]);
                assert!(stream.try_next().await.unwrap().is_none());
            }
            Ok::<_, StoreError>(())
        })
        .await;
        assert_eq!(result, Ok(()));
    }

    #[tokio::test]
    async fn empty_upload_succeeds_but_early_success_is_rejected() {
        for length in [0, 1] {
            let payload = Payload::Memory(Bytes::from_static(b"x"));
            let result = transfer(payload, 0..length, |_| async { Ok::<_, StoreError>(()) }).await;
            assert_eq!(result.is_ok(), length == 0);
        }
    }
}
