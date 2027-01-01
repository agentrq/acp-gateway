//! The one way the gateway makes HTTPS connections.

use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rustls::pki_types::CertificateDer;
use rustls::{ClientConfig, RootCertStore};

/// Whom the gateway trusts: this machine's certificates, as a company's own
/// are only there, and Mozilla's, for a machine that has none. Node's variable
/// for more of them counts as well. They are read once.
pub fn tls() -> Result<Arc<ClientConfig>, String> {
    static READ: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();
    let extra = || std::env::var_os("NODE_EXTRA_CA_CERTS");
    READ.get_or_init(|| tls_with(extra().as_deref().map(Path::new)))
        .clone()
}

fn tls_with(extra: Option<&Path>) -> Result<Arc<ClientConfig>, String> {
    let mut roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    if let Some(file) = extra {
        roots.add_parsable_certificates(extra_certificates(file));
    }
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config =
        ClientConfig::builder_with_provider(provider).with_safe_default_protocol_versions();
    Ok(Arc::new(
        config
            .map_err(|error| error.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth(),
    ))
}

/// The certificates of a PEM file; none when it cannot be read.
fn extra_certificates(file: &Path) -> Vec<CertificateDer<'static>> {
    use rustls::pki_types::pem::PemObject as _;
    CertificateDer::pem_file_iter(file)
        .into_iter()
        .flatten()
        .flatten()
        .collect()
}

/// A client that gives up on a server that does not answer. Like Node's own it
/// uses the environment's proxy only when told to.
pub fn client() -> Result<reqwest::Client, String> {
    built(builder()?)
}

/// A client for a question whose first answer counts, wherever it points to.
/// It speaks the HTTP that a WebSocket starts with.
pub fn asking_client() -> Result<reqwest::Client, String> {
    let once = reqwest::redirect::Policy::none();
    built(builder()?.http1_only().redirect(once))
}

fn built(builder: reqwest::ClientBuilder) -> Result<reqwest::Client, String> {
    builder.build().map_err(|error| because(&error))
}

fn builder() -> Result<reqwest::ClientBuilder, String> {
    let proxied = std::env::var_os("NODE_USE_ENV_PROXY").is_some_and(|value| value == "1");
    builder_with(proxied, Duration::from_secs(10), Duration::from_secs(60))
}

/// A client that waits this long to connect, and this long for more to arrive.
fn builder_with(
    proxied: bool,
    connect: Duration,
    read: Duration,
) -> Result<reqwest::ClientBuilder, String> {
    let tls = ClientConfig::clone(&*tls()?);
    let builder = reqwest::Client::builder();
    let builder = if proxied { builder } else { builder.no_proxy() };
    Ok(builder
        .user_agent(format!("acp-gateway/{}", crate::version()))
        .connect_timeout(connect)
        .read_timeout(read)
        .tls_backend_preconfigured(tls))
}

/// An error with what caused it, which is where the reason is.
pub fn because(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(error) = cause {
        let reason = error.to_string();
        if !text.contains(&reason) {
            text = format!("{text}: {reason}");
        }
        cause = error.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_client_can_be_made() {
        assert!(client().is_ok());
        assert!(tls_with(Some("/gone".as_ref())).is_ok());
    }

    #[test]
    fn a_file_without_certificates_adds_none() {
        assert_eq!(extra_certificates("/gone".as_ref()), []);
        assert_eq!(extra_certificates("Cargo.toml".as_ref()), []);
    }

    #[tokio::test]
    async fn a_server_that_does_not_answer_is_given_up_on() {
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", silent.local_addr().unwrap());
        let builder = builder_with(true, Duration::from_secs(5), Duration::from_millis(50));
        let client = built(builder.unwrap()).unwrap();
        let answer = tokio::time::timeout(Duration::from_secs(5), client.get(url).send());
        assert!(answer.await.unwrap().unwrap_err().is_timeout());
    }

    #[tokio::test]
    async fn it_says_which_program_asks() {
        let (url, request) = crate::registry::tests::serve_and_tell("200 OK", "");
        client().unwrap().get(url).send().await.unwrap();
        let agent = format!("user-agent: acp-gateway/{}", crate::version());
        assert!(request.join().unwrap().to_lowercase().contains(&agent));
    }

    #[tokio::test]
    async fn an_error_says_what_caused_it() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        drop(listener);
        let error = client().unwrap().get(url).send().await.unwrap_err();
        let text = because(&error);
        assert!(text.to_lowercase().contains("refused"), "{text}");
    }
}
