use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use axum::Router;
use axum::extract::FromRef;
use axum::routing::get;
use http::HeaderValue;
use miden_faucet_lib::types::AssetAmount;
use miden_pow_rate_limiter::{Challenge, ChallengeError, PoWRateLimiter, PoWRateLimiterConfig};
use miden_protocol::account::AccountId;
use miden_protocol::address::{Address, AddressId, NetworkId};
use miden_protocol::errors::{AccountIdError, AddressError};
use tokio::net::TcpListener;
use tower::ServiceBuilder;
use tower_http::cors::CorsLayer;
use tower_http::set_header::SetResponseHeaderLayer;
use tracing::instrument;
use url::Url;

use crate::COMPONENT;
use crate::api::get_metadata::get_metadata;
use crate::api::get_pow::get_pow;
use crate::api::get_tokens::{MintRequestError, get_tokens};
use crate::api_key::ApiKey;
use crate::funding_service_client::FundingServiceClient;

mod get_metadata;
mod get_pow;
mod get_tokens;

pub use get_metadata::Metadata;

// FAUCET STATE
// ================================================================================================

/// Serves the faucet's API server that handles token requests.
#[derive(Clone)]
pub struct ApiServer {
    funding_service: FundingServiceClient,
    max_claimable_amount: AssetAmount,
    metadata: Metadata,
    rate_limiter: PoWRateLimiter,
    api_keys: HashSet<ApiKey>,
}

impl ApiServer {
    pub fn new(
        metadata: Metadata,
        max_claimable_amount: AssetAmount,
        funding_service: FundingServiceClient,
        pow_secret: [u8; 32],
        rate_limiter_config: PoWRateLimiterConfig,
        api_keys: &[ApiKey],
    ) -> Self {
        let rate_limiter = PoWRateLimiter::new_with_cleanup(pow_secret, rate_limiter_config);

        ApiServer {
            funding_service,
            max_claimable_amount,
            metadata,
            rate_limiter,
            api_keys: api_keys.iter().cloned().collect::<HashSet<_>>(),
        }
    }

    fn router(self) -> Router {
        Router::new()
            .route("/get_metadata", get(get_metadata))
            .route("/pow", get(get_pow))
            .route("/get_tokens", get(get_tokens))
            .layer(
                ServiceBuilder::new()
                    .layer(SetResponseHeaderLayer::if_not_present(
                        http::header::CACHE_CONTROL,
                        HeaderValue::from_static("no-cache"),
                    ))
                    .layer(
                        CorsLayer::new()
                            .allow_origin(tower_http::cors::Any)
                            .allow_methods(tower_http::cors::Any)
                            .allow_headers([http::header::CONTENT_TYPE]),
                    ),
            )
            .layer(axum::middleware::from_fn(crate::logging::trace_request))
            .with_state(self)
    }

    /// Serves the faucet API endpoints.
    pub async fn serve(self, url: Url) -> anyhow::Result<()> {
        let listener = url
            .socket_addrs(|| None)
            .with_context(|| format!("failed to parse url {url}"))?;
        let listener = TcpListener::bind(&*listener)
            .await
            .with_context(|| format!("failed to bind TCP listener on {url}"))?;

        tracing::info!(target: COMPONENT, address = %url, "API server started");

        axum::serve(listener, self.router()).await.map_err(Into::into)
    }

    /// Submits a challenge to the `PoW` instance.
    ///
    /// The challenge is validated and added to the cache.
    ///
    /// # Errors
    /// Returns an error if:
    /// * The challenge is expired.
    /// * The challenge is invalid.
    /// * The challenge was already used.
    ///
    /// # Panics
    /// Panics if the current timestamp is before the UNIX epoch.
    #[instrument(target = COMPONENT, name = "server.submit_challenge", skip_all)]
    pub(crate) fn submit_challenge(
        &self,
        challenge: &str,
        nonce: u64,
        account_id: AccountId,
        api_key: ApiKey,
        request_complexity: u64,
    ) -> Result<(), MintRequestError> {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("current timestamp should be greater than unix epoch")
            .as_secs();
        let account_id_bytes: [u8; AccountId::SERIALIZED_SIZE] = account_id.into();
        let mut requestor = [0u8; 32];
        requestor[..AccountId::SERIALIZED_SIZE].copy_from_slice(&account_id_bytes);

        let mut challenge_bytes = [0u8; Challenge::SERIALIZED_SIZE];
        hex::decode_to_slice(challenge, &mut challenge_bytes)
            .map_err(|_| MintRequestError::PowError(ChallengeError::InvalidSerialization))?;
        let challenge = challenge_bytes.into();
        self.rate_limiter
            .submit_challenge(requestor, api_key, &challenge, nonce, timestamp, request_complexity)
            .map_err(MintRequestError::PowError)
    }

    /// Computes the request complexity for a given asset amount.
    pub(crate) fn compute_request_complexity(&self, base_units: u64) -> u64 {
        (base_units / self.metadata.base_amount) + 1
    }

    fn parse_recipient_account_id(&self, input: &str) -> Result<AccountId, AccountError> {
        if input.starts_with("0x") {
            AccountId::from_hex(input).map_err(AccountError::ParseId)
        } else {
            let (network_id, address) =
                Address::decode(input).map_err(AccountError::ParseAddress)?;
            let expected = &self.metadata.funder_account_id.network_id;
            if &network_id != expected {
                return Err(AccountError::WrongNetwork {
                    expected: expected.clone(),
                    actual: network_id,
                });
            }
            match address.id() {
                AddressId::AccountId(account_id) => Ok(account_id),
                _ => Err(AccountError::AddressNotIdBased),
            }
        }
    }

    fn validate_funding_request(
        &self,
        account_id: AccountId,
        amount: u64,
    ) -> Result<(), FundingRequestError> {
        if amount == 0 {
            return Err(FundingRequestError::ZeroAmount);
        }
        if account_id == self.metadata.funder_account_id.account_id {
            return Err(FundingRequestError::TargetIsFundingAccount);
        }
        Ok(())
    }
}

impl FromRef<ApiServer> for Metadata {
    fn from_ref(input: &ApiServer) -> Self {
        input.metadata.clone()
    }
}

impl FromRef<ApiServer> for PoWRateLimiter {
    fn from_ref(input: &ApiServer) -> Self {
        // Clone is cheap: only copies a 32-byte array and increments Arc reference counters.
        input.rate_limiter.clone()
    }
}

// ERRORS
// ================================================================================================

/// Errors that can occur when parsing an account ID or address.
#[derive(Debug, thiserror::Error)]
pub enum AccountError {
    #[error("account ID failed to parse: {0}")]
    ParseId(#[source] AccountIdError),
    #[error("account address failed to parse: {0}")]
    ParseAddress(#[source] AddressError),
    #[error("account address is not an ID based")]
    AddressNotIdBased,
    #[error("recipient address network '{actual}' does not match faucet network '{expected}'")]
    WrongNetwork { expected: NetworkId, actual: NetworkId },
}

#[derive(Debug, thiserror::Error)]
pub enum FundingRequestError {
    #[error("requested amount must be greater than zero")]
    ZeroAmount,
    #[error("the recipient cannot be the funding account")]
    TargetIsFundingAccount,
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::extract::{Query, State};
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use miden_faucet_lib::FaucetId;
    use miden_faucet_lib::requests::{GetTokensQueryParams, PowQueryParams};
    use miden_protocol::address::NetworkId;
    use miden_protocol::asset::FungibleAsset;
    use miden_protocol::testing::account_id::ACCOUNT_ID_REGULAR_PUBLIC_ACCOUNT_IMMUTABLE_CODE;

    use super::*;

    fn test_server(funding_url: Url) -> ApiServer {
        let interval = Duration::from_secs(60);
        ApiServer::new(
            Metadata {
                funder_account_id: FaucetId::new(FungibleAsset::mock_issuer(), NetworkId::Testnet),
                decimals: 0,
                explorer_url: None,
                base_amount: 1,
                token_amounts: vec![1],
            },
            AssetAmount::max(),
            FundingServiceClient::new(funding_url, interval).unwrap(),
            [0; 32],
            PoWRateLimiterConfig {
                challenge_lifetime: interval,
                cleanup_interval: interval,
                growth_rate: 1.0,
                baseline: 1,
            },
            &[],
        )
    }

    #[tokio::test]
    async fn both_endpoints_reject_invalid_funding_requests_before_pow() {
        let server = test_server(Url::parse("http://127.0.0.1:1").unwrap());
        let funder = &server.metadata.funder_account_id;
        let recipient =
            AccountId::try_from(ACCOUNT_ID_REGULAR_PUBLIC_ACCOUNT_IMMUTABLE_CODE).unwrap();

        for (account_id, amount, error) in [
            (recipient.to_hex(), 0, FundingRequestError::ZeroAmount),
            (funder.account_id.to_hex(), 1, FundingRequestError::TargetIsFundingAccount),
            (funder.to_bech32(), 1, FundingRequestError::TargetIsFundingAccount),
        ] {
            let pow = get_pow(
                State(server.clone()),
                Query(PowQueryParams {
                    account_id: account_id.clone(),
                    amount,
                    api_key: None,
                }),
            )
            .await
            .into_response();
            let tokens = get_tokens(
                State(server.clone()),
                Query(GetTokensQueryParams {
                    account_id,
                    asset_amount: amount,
                    challenge: String::new(),
                    nonce: 0,
                    api_key: None,
                }),
            )
            .await
            .into_response();

            for response in [pow, tokens] {
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                let body = axum::body::to_bytes(response.into_body(), 1024).await.unwrap();
                assert_eq!(body.as_ref(), error.to_string().as_bytes());
            }
        }
    }

    #[tokio::test]
    async fn both_endpoints_reject_bech32_addresses_from_other_networks() {
        let server = test_server(Url::parse("http://127.0.0.1:1").unwrap());
        let recipient =
            AccountId::try_from(ACCOUNT_ID_REGULAR_PUBLIC_ACCOUNT_IMMUTABLE_CODE).unwrap();
        let expected = NetworkId::Testnet;

        for actual in [NetworkId::Mainnet, NetworkId::Devnet, NetworkId::new("mlcl").unwrap()] {
            let wrong_address = Address::new(recipient).encode(actual.clone());
            let expected_error =
                AccountError::WrongNetwork { expected: expected.clone(), actual }.to_string();

            let pow = get_pow(
                State(server.clone()),
                Query(PowQueryParams {
                    account_id: wrong_address.clone(),
                    amount: 1,
                    api_key: None,
                }),
            )
            .await
            .into_response();
            let tokens = get_tokens(
                State(server.clone()),
                Query(GetTokensQueryParams {
                    account_id: wrong_address,
                    asset_amount: 1,
                    challenge: String::new(),
                    nonce: 0,
                    api_key: None,
                }),
            )
            .await
            .into_response();

            for response in [pow, tokens] {
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                let body = axum::body::to_bytes(response.into_body(), 1024).await.unwrap();
                assert_eq!(body.as_ref(), expected_error.as_bytes());
            }
        }
    }

    #[tokio::test]
    async fn parse_recipient_account_id_accepts_matching_network_and_hex() {
        let recipient =
            AccountId::try_from(ACCOUNT_ID_REGULAR_PUBLIC_ACCOUNT_IMMUTABLE_CODE).unwrap();
        let server = test_server(Url::parse("http://127.0.0.1:1").unwrap());

        let testnet_bech32 = Address::new(recipient).encode(NetworkId::Testnet);
        assert_eq!(server.parse_recipient_account_id(&testnet_bech32).unwrap(), recipient);
        assert_eq!(server.parse_recipient_account_id(&recipient.to_hex()).unwrap(), recipient);

        let mainnet_bech32 = Address::new(recipient).encode(NetworkId::Mainnet);
        assert!(matches!(
            server.parse_recipient_account_id(&mainnet_bech32),
            Err(AccountError::WrongNetwork {
                expected: NetworkId::Testnet,
                actual: NetworkId::Mainnet,
            })
        ));
    }

    #[tokio::test]
    async fn exported_http_spans_distinguish_rejections_from_failures() {
        use axum::body::Body;
        use http::Request;
        use opentelemetry::KeyValue;
        use opentelemetry::trace::{SpanKind, Status, TracerProvider as _};
        use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
        use tower::ServiceExt;
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::util::SubscriberInitExt;

        use crate::testing::stub_funding_service::{STUB_MAX_AMOUNT, serve_stub_funding_service};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        tokio::spawn(serve_stub_funding_service(listener));
        let app = test_server(url).router();

        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder().with_simple_exporter(exporter.clone()).build();
        // With only one subscriber, tracing can cache a callsite as disabled if a parallel
        // test hits it first. A second dispatch keeps interest checks local to each thread.
        let _other = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let _guard = tracing_subscriber::registry()
            .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("test")))
            .set_default();

        let recipient =
            AccountId::try_from(ACCOUNT_ID_REGULAR_PUBLIC_ACCOUNT_IMMUTABLE_CODE).unwrap();
        let overdraw =
            format!("/pow?account_id={}&amount={}", recipient.to_hex(), STUB_MAX_AMOUNT + 1);
        for (path, expected) in [
            ("/get_tokens?api_key=secret", StatusCode::BAD_REQUEST),
            ("/get_metadata", StatusCode::OK),
            (overdraw.as_str(), StatusCode::SERVICE_UNAVAILABLE),
        ] {
            let request = Request::get(path).body(Body::empty()).unwrap();
            assert_eq!(app.clone().oneshot(request).await.unwrap().status(), expected);
        }

        let spans = exporter.get_finished_spans().unwrap();
        let span = |name: &str| spans.iter().find(|s| s.name == name).unwrap();
        assert!(
            spans
                .iter()
                .flat_map(|s| &s.attributes)
                .all(|attr| !attr.value.as_str().contains("secret"))
        );
        for (name, route, status) in [
            ("server.get_tokens", "/get_tokens", 400_i64),
            ("server.get_metadata", "/get_metadata", 200),
            ("server.get_pow", "/pow", 503),
        ] {
            let server = span(name);
            assert_eq!(server.span_kind, SpanKind::Server);
            assert!(server.attributes.contains(&KeyValue::new("http.request.method", "GET")));
            assert!(server.attributes.contains(&KeyValue::new("http.route", route)));
            assert!(
                server.attributes.contains(&KeyValue::new("http.response.status_code", status))
            );
        }
        assert_eq!(span("server.get_tokens").status, Status::Unset);
        assert_eq!(span("server.get_metadata").status, Status::Unset);
        let failure = span("server.get_pow");
        assert!(matches!(failure.status, Status::Error { .. }));
        assert!(failure.attributes.contains(&KeyValue::new("error.type", "503")));

        // The second balance lookup uses the cached response.
        let clients: Vec<_> = spans.iter().filter(|s| s.span_kind == SpanKind::Client).collect();
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].parent_span_id, span("server.get_metadata").span_context.span_id());
        assert!(
            clients[0]
                .attributes
                .contains(&KeyValue::new("http.response.status_code", 200_i64))
        );
    }
}
