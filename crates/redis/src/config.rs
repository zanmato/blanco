//! Reading a Blanco Redis connection URL into fred's client configuration.
//!
//! The URL is fred's own (`redis`, `rediss`, `redis-cluster`,
//! `redis-sentinel` and their TLS forms, `node=` for further seed nodes,
//! `sentinelServiceName=`) plus parameters of Blanco's, which are taken off
//! before fred reads it: the client name and the TLS options fred's URL
//! cannot carry.

use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use fred::prelude::{Config, ServerConfig, TlsConfig, TlsConnector};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, RootCertStore, SignatureScheme};
use rustls_pki_types::pem::PemObject as _;

/// The name the connection gives itself with `CLIENT SETNAME`.
pub const CLIENT_NAME_PARAM: &str = "client_name";
/// A PEM file of the certificates the server's must chain to, in place of
/// the system's.
pub const TLS_CA_PARAM: &str = "tls_ca";
/// A PEM client certificate and its key, for servers that ask for one.
pub const TLS_CERT_PARAM: &str = "tls_cert";
pub const TLS_KEY_PARAM: &str = "tls_key";
/// `false` accepts any certificate the server shows.
pub const TLS_VERIFY_PARAM: &str = "tls_verify";
/// The name the certificate is checked against, when the URL's host is not
/// it: the server's own host behind an SSH tunnel's local end.
pub const TLS_SERVER_NAME_PARAM: &str = "tls_server_name";

/// How the servers of a connection are laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Topology {
    Standalone,
    Cluster,
    Sentinel,
}

pub struct ConnectionOptions {
    pub config: Config,
    pub client_name: Option<String>,
    pub topology: Topology,
    pub display_name: String,
}

#[derive(Default)]
struct TlsOptions {
    ca_file: Option<String>,
    cert_file: Option<String>,
    key_file: Option<String>,
    verify: bool,
    server_name: Option<String>,
}

pub fn parse(connection_string: &str) -> Result<ConnectionOptions> {
    let mut url = url::Url::parse(connection_string)
        .map_err(|error| anyhow!(t!("redis.invalid_url", error = error)))?;
    let mut client_name = None;
    let mut tls = TlsOptions {
        verify: true,
        ..TlsOptions::default()
    };
    let others: Vec<(String, String)> = url
        .query_pairs()
        .filter_map(|(key, value)| {
            let value = value.to_string();
            let present = Some(value.clone()).filter(|value| !value.is_empty());
            match key.as_ref() {
                CLIENT_NAME_PARAM => client_name = present,
                TLS_CA_PARAM => tls.ca_file = present,
                TLS_CERT_PARAM => tls.cert_file = present,
                TLS_KEY_PARAM => tls.key_file = present,
                TLS_VERIFY_PARAM => tls.verify = value != "false",
                TLS_SERVER_NAME_PARAM => tls.server_name = present,
                _ => return Some((key.to_string(), value)),
            }
            None
        })
        .collect();
    if others.is_empty() {
        url.set_query(None);
    } else {
        url.query_pairs_mut().clear().extend_pairs(others);
    }

    let scheme = url.scheme().to_string();
    let topology = if scheme.ends_with("-cluster") {
        Topology::Cluster
    } else if scheme.ends_with("-sentinel") {
        Topology::Sentinel
    } else {
        Topology::Standalone
    };
    let uses_tls = scheme.starts_with("rediss") || scheme.starts_with("valkeys");

    let mut config = Config::from_url(url.as_str())
        .map_err(|error| anyhow!(t!("redis.invalid_url", error = error)))?;
    config.tls = if uses_tls {
        Some(tls_config(&tls)?)
    } else {
        None
    };
    if uses_tls
        && let Some(server_name) = &tls.server_name
        && let ServerConfig::Centralized { server } = &mut config.server
    {
        server.tls_server_name = Some(server_name.as_str().into());
    }

    let host = url.host_str().unwrap_or("localhost");
    let display_name = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };
    let database = url.path().trim_start_matches('/');
    let display_name = if database.is_empty() || topology == Topology::Cluster {
        display_name
    } else {
        format!("{display_name}/{database}")
    };

    Ok(ConnectionOptions {
        config,
        client_name,
        topology,
        display_name,
    })
}

fn tls_config(options: &TlsOptions) -> Result<TlsConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .map_err(|error| anyhow!(t!("redis.tls_failed", error = error)))?;
    let builder = if options.verify {
        builder.with_root_certificates(root_certificates(options.ca_file.as_deref())?)
    } else {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyCertificate(
                provider.signature_verification_algorithms,
            )))
    };
    let config = match (&options.cert_file, &options.key_file) {
        (Some(cert_file), Some(key_file)) => {
            let certificates = CertificateDer::pem_file_iter(cert_file)
                .and_then(|certificates| certificates.collect::<Result<Vec<_>, _>>())
                .map_err(|error| {
                    anyhow!(t!(
                        "redis.tls_file_unreadable",
                        path = cert_file,
                        error = error
                    ))
                })?;
            let key = PrivateKeyDer::from_pem_file(key_file).map_err(|error| {
                anyhow!(t!(
                    "redis.tls_file_unreadable",
                    path = key_file,
                    error = error
                ))
            })?;
            builder
                .with_client_auth_cert(certificates, key)
                .map_err(|error| anyhow!(t!("redis.tls_failed", error = error)))?
        }
        (None, None) => builder.with_no_client_auth(),
        _ => bail!(t!("redis.tls_certificate_needs_key")),
    };
    Ok(TlsConnector::from(config).into())
}

fn root_certificates(ca_file: Option<&str>) -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    match ca_file {
        Some(path) => {
            let certificates = CertificateDer::pem_file_iter(path).map_err(|error| {
                anyhow!(t!("redis.tls_file_unreadable", path = path, error = error))
            })?;
            for certificate in certificates {
                let certificate = certificate.map_err(|error| {
                    anyhow!(t!("redis.tls_file_unreadable", path = path, error = error))
                })?;
                roots.add(certificate).map_err(|error| {
                    anyhow!(t!("redis.tls_file_unreadable", path = path, error = error))
                })?;
            }
        }
        None => {
            // One unreadable system certificate should not refuse every
            // server, so only a store left empty is an error.
            let native = rustls_native_certs::load_native_certs();
            for certificate in native.certs {
                if let Err(error) = roots.add(certificate) {
                    tracing::debug!("Skipping a system certificate: {error}");
                }
            }
            if roots.is_empty() {
                let error = native
                    .errors
                    .first()
                    .map(ToString::to_string)
                    .unwrap_or_default();
                bail!(t!("redis.tls_no_system_certificates", error = error));
            }
        }
    }
    Ok(roots)
}

/// Accepts whatever certificate the server shows, for servers with a self
/// signed one the user chose to trust. The handshake's signatures are still
/// checked, so the session is encrypted to the holder of that certificate.
#[derive(Debug)]
struct AnyCertificate(WebPkiSupportedAlgorithms);

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, certificate, signature, &self.0)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, certificate, signature, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blanco_parameters_are_taken_off_the_url() {
        let options = parse("redis://:secret@cache.local:6390/3?client_name=reports").unwrap();
        assert_eq!(options.client_name.as_deref(), Some("reports"));
        assert_eq!(options.display_name, "cache.local:6390/3");
        assert_eq!(options.topology, Topology::Standalone);
        assert_eq!(options.config.database, Some(3));
        assert!(options.config.tls.is_none());
    }

    #[test]
    fn cluster_and_sentinel_urls_name_their_topology() {
        let cluster =
            parse("redis-cluster://node1:7000?node=node2:7001&client_name=Blanco").unwrap();
        assert_eq!(cluster.topology, Topology::Cluster);
        assert!(matches!(
            cluster.config.server,
            ServerConfig::Clustered { ref hosts, .. } if hosts.len() == 2
        ));
        let sentinel = parse("redis-sentinel://sentinel:26379/2?sentinelServiceName=main").unwrap();
        assert_eq!(sentinel.topology, Topology::Sentinel);
        assert!(matches!(
            sentinel.config.server,
            ServerConfig::Sentinel { ref service_name, .. } if service_name.as_str() == "main"
        ));
    }

    #[test]
    fn tls_takes_the_server_name_behind_a_tunnel() {
        let options =
            parse("rediss://127.0.0.1:40123/0?tls_verify=false&tls_server_name=cache.example.com")
                .unwrap();
        assert!(options.config.tls.is_some());
        let ServerConfig::Centralized { server } = &options.config.server else {
            panic!("not centralized");
        };
        assert_eq!(
            server
                .tls_server_name
                .as_ref()
                .map(|name| name.to_string())
                .as_deref(),
            Some("cache.example.com")
        );
    }

    #[test]
    fn a_client_certificate_needs_its_key() {
        let error = parse("rediss://cache:6379/0?tls_verify=false&tls_cert=/tmp/cert.pem")
            .err()
            .unwrap();
        assert_eq!(error.to_string(), t!("redis.tls_certificate_needs_key"));
    }
}
