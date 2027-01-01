//! Satellite imagery provider abstraction
//!
//! This module provides traits and implementations for downloading satellite
//! imagery from the providers listed in [`catalog`] (Bing Maps, Apple Maps,
//! Google GO2, ArcGIS, USGS, Google Maps, MapBox).
//!
//! # Factory
//!
//! The service builds providers with [`AsyncProviderFactory`] on one
//! [`MultiplexedClient`]; every download goes through an [`AsyncProvider`].
//! The sync [`Provider`] types and [`ProviderFactory`] are legacy and have no
//! production caller. See `docs/dev/imagery-download-design.md`.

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
pub(crate) use redact::redact_error;
pub use types::{AsyncProvider, Provider, ProviderError};
pub use usgs::{AsyncUsgsProvider, UsgsProvider};

#[cfg(test)]
pub use http::tests::{refused_url, MockAsyncHttpClient, MockHttpClient};
