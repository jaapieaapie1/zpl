//! Stands in front of the generated service, which only calls a handler once the whole
//! message is in memory: checks the API key, the load and the rate limit on the request
//! head, then reads the message within the body budget, as `POST /render` does.

use std::convert::Infallible;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use async_compression::tokio::bufread::{GzipDecoder, ZstdDecoder};
use async_compression::zstd::DParameter;
use axum::http;
use futures_util::{stream, TryStreamExt};
use http_body_util::{BodyExt, StreamBody};
use hyper::body::{Bytes, Frame};
use opentelemetry_http::HeaderExtractor;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio_util::bytes::BytesMut;
use tokio_util::io::StreamReader;
use tonic::body::Body;
use tonic::server::NamedService;
use tonic::transport::server::{Connected, TcpConnectInfo};
use tonic::{Extensions, Status};
use tower_service::Service;
use tracing::Instrument;

use super::{denied, overloaded};
use crate::admission::{Admission, BodyOwner, BodyReservation, BODY_UNIT_BYTES};
use crate::billing::{Billing, Caller, Quota};
use crate::{body_read_deadline, telemetry, BODY_IDLE_TIMEOUT, MAX_BODY_BYTES};

const RENDER_PATH: &str = "/zpl.v1.Renderer/Render";
/// Largest zstd window accepted (8 MiB, what RFC 8878 recommends supporting): the decoder
/// allocates it outside the body budget.
const ZSTD_WINDOW_LOG_MAX: u32 = 23;

/// What the gate established about a request, for its handler.
pub(super) struct Admitted {
    pub caller: Option<Caller>,
    pub quota: Option<Quota>,
    pub reservation: BodyReservation,
}

#[derive(Clone)]
struct Slot(Arc<Mutex<Option<Admitted>>>);

pub(super) fn take_admitted(extensions: &Extensions) -> Option<Admitted> {
    extensions.get::<Slot>()?.0.lock().expect("admitted lock").take()
}

#[derive(Clone)]
pub struct Gate<S> {
    pub(super) inner: S,
    pub(super) billing: Option<Arc<Billing>>,
    pub(super) admission: Arc<Admission>,
    pub(super) traced: bool,
}

impl<S: NamedService> NamedService for Gate<S> {
    const NAME: &'static str = S::NAME;
}

impl<S> Service<http::Request<Body>> for Gate<S>
where
    S: Service<http::Request<Body>, Response = http::Response<Body>, Error = Infallible> + Clone + Send + 'static,
    S::Future: Send,
{
    type Response = http::Response<Body>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Infallible>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: http::Request<Body>) -> Self::Future {
        if request.uri().path() != RENDER_PATH {
            return Box::pin(self.inner.call(request));
        }
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        let (billing, admission) = (self.billing.clone(), self.admission.clone());
        let span = self.traced.then(|| telemetry::grpc_span(&HeaderExtractor(request.headers())));
        let respond = async move {
            match admit(request, billing.as_deref(), &admission).await {
                Ok(request) => inner.call(request).await,
                Err(status) => Ok(status.into_http()),
            }
        };
        match span {
            None => Box::pin(respond),
            Some(span) => Box::pin(async move {
                let response = respond.instrument(span.clone()).await?;
                telemetry::record_grpc_status(&span, response.headers());
                Ok(response)
            }),
        }
    }
}

async fn admit(
    request: http::Request<Body>,
    billing: Option<&Billing>,
    admission: &Admission,
) -> Result<http::Request<Body>, Status> {
    // Shedding comes before the rate limit, so UNAVAILABLE costs no token.
    let caller = billing.map(|billing| billing.check_key(request.headers())).transpose().map_err(denied)?;
    admission.check().map_err(overloaded)?;
    let quota = match (billing, &caller) {
        (Some(billing), Some(caller)) => billing.take_token(caller).map_err(denied)?,
        _ => None,
    };

    let owner = match &caller {
        Some(caller) => Some(BodyOwner::Key(caller.key_id)),
        None => request
            .extensions()
            .get::<<tokio::net::TcpStream as Connected>::ConnectInfo>()
            .and_then(TcpConnectInfo::remote_addr)
            .map(|peer| BodyOwner::peer(peer.ip())),
    };
    let mut reservation = admission.body_reservation(owner.as_ref());

    let (mut head, body) = request.into_parts();
    let encoding = head.headers.remove("grpc-encoding");
    let encoding = match encoding.as_ref().map(|v| v.as_bytes()) {
        None | Some(b"identity") => Encoding::Identity,
        Some(b"gzip") => Encoding::Gzip,
        Some(b"zstd") => Encoding::Zstd,
        Some(_) => return Err(Status::unimplemented("unsupported grpc-encoding; use gzip or zstd")),
    };
    let chunks = read_message(body, encoding, admission, &mut reservation).await?;
    head.headers.remove(http::header::CONTENT_LENGTH);
    head.extensions.insert(Slot(Arc::new(Mutex::new(Some(Admitted { caller, quota, reservation })))));
    let frames = stream::iter(chunks.into_iter().map(|chunk| Ok::<_, Status>(Frame::data(chunk))));
    Ok(http::Request::from_parts(head, Body::new(StreamBody::new(frames))))
}

#[derive(Clone, Copy)]
enum Encoding {
    Identity,
    Gzip,
    Zstd,
}

fn unreadable(e: io::Error) -> Status {
    Status::invalid_argument(format!("failed to read the message: {e}"))
}

/// The request's one message, decompressed, as an uncompressed gRPC frame in pieces.
/// `reservation` grows as they arrive.
async fn read_message(
    body: Body,
    encoding: Encoding,
    admission: &Admission,
    reservation: &mut BodyReservation,
) -> Result<Vec<Bytes>, Status> {
    let mut wire = StreamReader::new(body.into_data_stream().map_err(io::Error::other));
    let mut prefix = [0; 5];
    tokio::time::timeout(BODY_IDLE_TIMEOUT, wire.read_exact(&mut prefix))
        .await
        .map_err(|_| too_slow(BODY_IDLE_TIMEOUT))?
        .map_err(unreadable)?;
    let [compressed, len @ ..] = prefix;
    let len = u32::from_be_bytes(len);
    if len as usize > MAX_BODY_BYTES {
        return Err(too_large());
    }

    let deadline = body_read_deadline(Some(len.into()));
    let read = async {
        let mut message = (&mut wire).take(len.into());
        let chunks = {
            let mut decoded: Box<dyn AsyncRead + Send + Unpin + '_> = match (compressed, encoding) {
                (0, _) => Box::new(&mut message),
                (1, Encoding::Gzip) => Box::new(GzipDecoder::new(&mut message)),
                (1, Encoding::Zstd) => Box::new(ZstdDecoder::with_params(
                    &mut message,
                    &[DParameter::window_log_max(ZSTD_WINDOW_LOG_MAX)],
                )),
                _ => return Err(Status::invalid_argument("invalid compression flag")),
            };
            read_chunks(&mut decoded, (len as usize).clamp(256, BODY_UNIT_BYTES), admission, reservation).await?
        };
        if message.limit() > 0 {
            return Err(Status::invalid_argument("the message is truncated or has trailing data"));
        }
        if wire.read(&mut [0]).await.map_err(unreadable)? > 0 {
            return Err(Status::invalid_argument("expected a single message"));
        }
        Ok(chunks)
    };
    tokio::time::timeout(deadline, read).await.map_err(|_| too_slow(deadline))?
}

/// Reads `decoded` to its end, after an uncompressed frame prefix.
async fn read_chunks(
    decoded: &mut (dyn AsyncRead + Send + Unpin),
    first_capacity: usize,
    admission: &Admission,
    reservation: &mut BodyReservation,
) -> Result<Vec<Bytes>, Status> {
    let mut chunks = vec![Bytes::new()];
    let mut total = 0;
    let mut capacity = first_capacity;
    loop {
        let mut chunk = BytesMut::with_capacity(capacity);
        while chunk.len() < capacity {
            if decoded.read_buf(&mut chunk).await.map_err(unreadable)? == 0 {
                break;
            }
        }
        let ended = chunk.len() < capacity;
        total += chunk.len();
        if total > MAX_BODY_BYTES {
            return Err(too_large());
        }
        admission.reserve_body(reservation, total).await.map_err(overloaded)?;
        chunks.push(chunk.freeze());
        if ended {
            break;
        }
        capacity = BODY_UNIT_BYTES;
    }
    let mut prefix = [0; 5];
    prefix[1..].copy_from_slice(&(total as u32).to_be_bytes());
    chunks[0] = Bytes::copy_from_slice(&prefix);
    Ok(chunks)
}

fn too_large() -> Status {
    Status::out_of_range(format!("the message exceeds {MAX_BODY_BYTES} bytes"))
}

fn too_slow(deadline: std::time::Duration) -> Status {
    Status::deadline_exceeded(format!("the message did not arrive in full within {} s", deadline.as_secs()))
}
