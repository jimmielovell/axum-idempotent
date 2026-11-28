#![doc = include_str!("../README.md")]

use axum::RequestExt;
use axum::extract::Request;
use axum::http::HeaderValue;
use axum::response::Response;
use ruts::Session;
use ruts::store::{SessionStore, Ttl};
use serde_bytes::ByteBuf;
use std::error::Error;
use std::fmt::{self, Debug};
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tower_layer::Layer;
use tower_service::Service;

mod utils;

mod config;
pub use crate::config::IdempotentOptions;
#[cfg(feature = "layered-store")]
pub use crate::config::LayeredCachePolicy;
use crate::utils::{bytes_to_response, hash_request, response_to_bytes};

mod sealed {
    pub trait Sealed {}
}

/// Strategy converting a resolved response [`Ttl`] into a store's `WriteTtl`.
pub trait TtlPolicy<T: SessionStore>: sealed::Sealed + Clone + Send + Sync + 'static {
    fn resolve(&self, field_ttl: Ttl) -> T::WriteTtl;
}

/// Default TTL policy: writes cached responses using the plain [`Ttl`].
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultPolicy;

impl sealed::Sealed for DefaultPolicy {}

impl<T: SessionStore> TtlPolicy<T> for DefaultPolicy {
    #[inline]
    fn resolve(&self, field_ttl: Ttl) -> T::WriteTtl {
        field_ttl.into()
    }
}

#[cfg(feature = "layered-store")]
impl sealed::Sealed for LayeredCachePolicy {}

#[cfg(feature = "layered-store")]
impl<T> TtlPolicy<T> for LayeredCachePolicy
where
    T: SessionStore<WriteTtl = ruts::store::LayeredTtl>,
{
    #[inline]
    fn resolve(&self, field_ttl: Ttl) -> ruts::store::LayeredTtl {
        match *self {
            Self::HotCacheTtl(hot_ttl) => field_ttl.with_hot_ttl(hot_ttl),
            Self::ColdOnly => field_ttl.cold_only(),
            Self::HotOnly => field_ttl.hot_only(),
        }
    }
}

/// Service that handles idempotent request processing.
pub struct IdempotentService<S, T, P = DefaultPolicy> {
    inner: S,
    config: Arc<IdempotentOptions>,
    policy: P,
    phantom: PhantomData<fn() -> T>,
}

impl<S: Clone, T, P: Clone> Clone for IdempotentService<S, T, P> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            config: Arc::clone(&self.config),
            policy: self.policy.clone(),
            phantom: PhantomData,
        }
    }
}

impl<S: Debug, T, P: Debug> Debug for IdempotentService<S, T, P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IdempotentService")
            .field("inner", &self.inner)
            .field("config", &self.config)
            .field("policy", &self.policy)
            .finish()
    }
}

impl<S, T> IdempotentService<S, T, DefaultPolicy> {
    pub fn new(inner: S, config: IdempotentOptions) -> Self {
        Self::from_shared(inner, Arc::new(config), DefaultPolicy)
    }
}

impl<S, T, P> IdempotentService<S, T, P> {
    fn from_shared(inner: S, config: Arc<IdempotentOptions>, policy: P) -> Self {
        Self {
            inner,
            config,
            policy,
            phantom: PhantomData,
        }
    }
}

impl<S, T, P> Service<Request> for IdempotentService<S, T, P>
where
    S: Service<Request, Response = Response> + Clone + Send + 'static,
    S::Error: Send,
    S::Future: Send + 'static,
    T: SessionStore,
    P: TtlPolicy<T>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: Request) -> Self::Future {
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        let config = Arc::clone(&self.config);
        let policy = self.policy.clone();

        if config.body_cache_ttl.is_zero() {
            return Box::pin(inner.call(req));
        }

        Box::pin(async move {
            let session = match req.extract_parts::<Session<T>>().await {
                Ok(session) => session,
                Err(err) => {
                    tracing::error!("Failed to extract Session from request: {err:?}");
                    // Forward the request to the inner service without idempotency.
                    return inner.call(req).await;
                }
            };

            let (req, hash) = match hash_request(req, &config).await {
                Ok(request_and_key) => request_and_key,
                // The body was consumed while being read, or key validation failed.
                Err(res) => return Ok(*res),
            };

            if let Some(hash) = &hash {
                match check_cached_response(hash, &session).await {
                    Ok(Some(mut res)) => {
                        res.headers_mut().insert(
                            config.replay_header_name.clone(),
                            HeaderValue::from_static("true"),
                        );
                        return Ok(res);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        tracing::error!("Failed to check idempotent cached response: {err:?}");
                    }
                }
            }

            let res = inner.call(req).await?;
            let status_code = res.status();
            if !config.ignored_res_status_codes.contains(&status_code) {
                if let Some(hash) = &hash {
                    if session.id().is_none() {
                        return Ok(res);
                    }

                    let cookie_ttl = session
                        .cookie_max_age()
                        .and_then(|secs| Ttl::new(i64::try_from(secs).ok()?).ok());
                    let field_ttl = cookie_ttl
                        .map_or(config.body_cache_ttl, |ttl| ttl.min(config.body_cache_ttl));
                    if field_ttl.is_zero() {
                        return Ok(res);
                    }

                    let (res, response_bytes) =
                        response_to_bytes(res, config.max_cached_response_size).await;

                    let Some(response_bytes) = response_bytes else {
                        return Ok(res);
                    };

                    let response_bytes = ByteBuf::from(response_bytes);
                    let write_ttl = policy.resolve(field_ttl);

                    if let Err(err) = session.set(hash, &response_bytes, write_ttl).await {
                        tracing::error!("Failed to cache idempotent response: {err:?}");
                    }

                    return Ok(res);
                }
            }

            Ok(res)
        })
    }
}

/// Layer to apply [`IdempotentService`] middleware in `axum`.
///
/// This layer caches responses in a session store and returns the cached response
/// for identical requests within the configured expiration time.
///
/// # Example
/// ```rust,no_run
/// use std::sync::Arc;
/// use axum::Router;
/// use axum::routing::get;
/// use ruts::{CookieOptions, SessionLayer};
/// use ruts::store::moka::MokaStore;
/// use axum_idempotent::{IdempotentLayer, IdempotentOptions};
/// use tower_cookies::CookieManagerLayer;
///
/// #[tokio::main]
/// async fn main() {
///     let store = Arc::new(MokaStore::builder().build());
///
///     let idempotent_options = IdempotentOptions::default().expire_after(3);
///     let idempotent_layer = IdempotentLayer::<MokaStore>::new(idempotent_options);
///
///     let app = Router::new()
///         .route("/test", get(|| async { "Hello, World!" }))
///         .layer(idempotent_layer)
///         .layer(SessionLayer::new(store)
///             .with_cookie_options(CookieOptions::build().name("session").max_age(10).path("/")))
///         .layer(CookieManagerLayer::new());
///     let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
///     axum::serve(listener, app).await.unwrap();
/// }
/// ```
pub struct IdempotentLayer<T, P = DefaultPolicy> {
    config: Arc<IdempotentOptions>,
    policy: P,
    phantom: PhantomData<fn() -> T>,
}

impl<T, P: Clone> Clone for IdempotentLayer<T, P> {
    fn clone(&self) -> Self {
        Self {
            config: Arc::clone(&self.config),
            policy: self.policy.clone(),
            phantom: PhantomData,
        }
    }
}

impl<T, P: Debug> Debug for IdempotentLayer<T, P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IdempotentLayer")
            .field("config", &self.config)
            .field("policy", &self.policy)
            .finish()
    }
}

impl<T> IdempotentLayer<T, DefaultPolicy> {
    pub fn new(config: IdempotentOptions) -> Self {
        Self {
            config: Arc::new(config),
            policy: DefaultPolicy,
            phantom: PhantomData,
        }
    }

    /// Configures a tier-placement policy when backed by a
    /// [`ruts::store::layered::LayeredStore`].
    ///
    /// Requires the `layered-store` feature. Enforced at compile time to only
    /// apply to stores whose `WriteTtl` is [`ruts::store::LayeredTtl`].
    #[cfg(feature = "layered-store")]
    pub fn with_layered_policy(
        self,
        policy: LayeredCachePolicy,
    ) -> IdempotentLayer<T, LayeredCachePolicy>
    where
        T: SessionStore<WriteTtl = ruts::store::LayeredTtl>,
    {
        IdempotentLayer {
            config: self.config,
            policy,
            phantom: PhantomData,
        }
    }
}

impl<S, T, P: Clone> Layer<S> for IdempotentLayer<T, P> {
    type Service = IdempotentService<S, T, P>;

    fn layer(&self, service: S) -> Self::Service {
        IdempotentService::from_shared(service, Arc::clone(&self.config), self.policy.clone())
    }
}

async fn check_cached_response<T: SessionStore>(
    hash: &str,
    session: &Session<T>,
) -> Result<Option<Response>, Box<dyn Error + Send + Sync>> {
    let Some(bytes) = session.get::<ByteBuf>(hash).await? else {
        return Ok(None);
    };

    Ok(Some(bytes_to_response(bytes.into_vec())?))
}
