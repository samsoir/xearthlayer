//! Satellite imagery provider abstraction
//!
//! This module provides traits and implementations for downloading satellite
//! imagery from various providers (Bing Maps, Google, NAIP, etc.).
//!
//! # Factory Pattern
//!
//! For centralized provider creation, use the [`ProviderFactory`]:
//!
//! ```ignore
//! use xearthlayer::provider::{ProviderFactory, ProviderConfig, ReqwestClient};
//!
//! let http_client = ReqwestClient::new()?;
//! let factory = ProviderFactory::new(http_client);
//! let (provider, name, max_zoom) = factory.create(&ProviderConfig::Bing)?;
//! ```

mod apple;
mod arcgis;
mod bing;
pub mod catalog;
mod connect_limit;
mod factory;
mod go2;
mod google;
mod http;
mod mapbox;
pub mod multiplexed;
mod redact;
mod types;
mod usgs;

pub use apple::{
    AppleHost, AppleMapsProvider, AppleTokenStatus, AppleTokenStatusSnapshot,
    AsyncAppleMapsProvider,
};
pub use arcgis::{ArcGisProvider, AsyncArcGisProvider};
pub use bing::{AsyncBingMapsProvider, BingMapsProvider};
pub use catalog::{ProviderCredential, ProviderEntry, PROVIDERS};
pub use factory::{AsyncProviderFactory, AsyncProviderType, ProviderConfig, ProviderFactory};
pub use go2::{AsyncGo2Provider, Go2Provider};
pub use google::{AsyncGoogleMapsProvider, GoogleMapsProvider};
pub use http::{
    max_connecting, pool_max_idle_per_host, AsyncHttpClient, AsyncReqwestClient, HttpClient,
    ReqwestClient, DEFAULT_CONNECT_TIMEOUT_SECS,
};
pub use mapbox::{AsyncMapBoxProvider, MapBoxProvider};
pub use multiplexed::{
    http2_connections_per_host, HostProtocols, MultiplexedClient, Protocol, ProtocolReader,
    ProtocolSource, ReqwestFactory, RouteLimits, STREAMS_PER_CONNECTION,
};
pub use redact::{redact_error, redact_url, CREDENTIAL_PARAMS, REDACTED};
pub use types::{AsyncProvider, Provider, ProviderError};
pub use usgs::{AsyncUsgsProvider, UsgsProvider};

#[cfg(test)]
pub use http::tests::{refused_url, MockAsyncHttpClient, MockHttpClient};
