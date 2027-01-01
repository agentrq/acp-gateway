//! The one way the gateway makes HTTPS connections.

use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use hyper_util::client::proxy::matcher::{Intercept, Matcher};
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

/// The proxies to use. As Node does, the gateway heeds those the environment
/// names only when `NODE_USE_ENV_PROXY` says so.
#[derive(Debug, Default)]
pub struct Proxies {
    http: Option<String>,
    https: Option<String>,
    none_for: String,
}

impl Proxies {
    /// Those this process's environment names.
    pub fn of_environment() -> Self {
        Self::of(|name| std::env::var(name).ok())
    }

    pub(crate) fn of(variable: impl Fn(&str) -> Option<String>) -> Self {
        if variable("NODE_USE_ENV_PROXY").as_deref() != Some("1") {
            return Self::default();
        }
        let either = |name: &str| variable(name).or_else(|| variable(&name.to_uppercase()));
        let named = |name| either(name).filter(|proxy| !proxy.is_empty());
        let http = named("http_proxy");
        Self {
            https: named("https_proxy").or_else(|| http.clone()),
            http,
            none_for: either("no_proxy").unwrap_or_default(),
        }
    }

    /// The proxy that leads to `host`, if one is to be used.
    pub fn proxy(&self, secure: bool, host: &str, port: u16) -> Result<Option<Intercept>, String> {
        let proxies = Matcher::builder()
            .http(self.http.clone().unwrap_or_default())
            .https(self.https.clone().unwrap_or_default())
            .no(self.none_for.clone())
            .build_strict()
            .map_err(|error| because(&error))?;
        let scheme = if secure { "https" } else { "http" };
        let to = format!("{scheme}://{host}:{port}/").parse();
        let proxy = proxies.intercept(&to.map_err(|_| format!("{host} is no host"))?);
        match proxy.as_ref().and_then(|proxy| proxy.uri().scheme_str()) {
            None | Some("http") => Ok(proxy),
            Some(other) => Err(format!("a proxy has to be reached over http, not {other}")),
        }
    }

    fn set(&self, mut builder: reqwest::ClientBuilder) -> Result<reqwest::ClientBuilder, String> {
        builder = builder.no_proxy();
        let http = self.http.as_ref().map(reqwest::Proxy::http);
        let https = self.https.as_ref().map(reqwest::Proxy::https);
        for proxy in http.into_iter().chain(https) {
            let proxy = proxy.map_err(|error| because(&error))?;
            let none_for = reqwest::NoProxy::from_string(&self.none_for);
            builder = builder.proxy(proxy.no_proxy(none_for));
        }
        Ok(builder)
    }
}

fn builder() -> Result<reqwest::ClientBuilder, String> {
    let proxies = Proxies::of_environment();
    builder_with(&proxies, Duration::from_secs(10), Duration::from_secs(60))
}

/// A client that waits this long to connect, and this long for more to arrive.
fn builder_with(
    proxies: &Proxies,
    connect: Duration,
    read: Duration,
) -> Result<reqwest::ClientBuilder, String> {
    let tls = ClientConfig::clone(&*tls()?);
    let builder = reqwest::Client::builder();
    Ok(proxies
        .set(builder)?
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

    fn proxies(variables: &[(&str, &str)]) -> Proxies {
        let on = [("NODE_USE_ENV_PROXY", "1")];
        let all = [&on, variables].concat();
        let value = |name: &str| Some(all.iter().find(|(known, _)| *known == name)?.1.to_owned());
        Proxies::of(value)
    }

    #[test]
    fn proxies_are_chosen_as_node_does() {
        let to = |variables: &[(&str, &str)], secure| {
            let proxy = proxies(variables).proxy(secure, "h.example", 443);
            proxy.map(|proxy| proxy.map(|proxy| proxy.uri().host().unwrap().to_owned()))
        };
        let named = |host: &str| Ok(Some(host.to_owned()));
        let both = [("HTTP_PROXY", "http://a:1"), ("https_proxy", "http://b:1")];
        assert_eq!(
            (to(&both, false), to(&both, true)),
            (named("a"), named("b"))
        );
        assert_eq!(to(&both[..1], true), named("a"));
        assert_eq!(
            to(&[("http_proxy", "http://c:1"), both[0]], false),
            named("c")
        );
        assert_eq!(to(&[both[0], ("NO_PROXY", ".example")], false), Ok(None));
        assert_eq!(to(&[("HTTP_PROXY", "")], false), Ok(None));
        let over_tls = to(&[("HTTP_PROXY", "https://a:1")], false).unwrap_err();
        assert!(over_tls.ends_with("over http, not https"), "{over_tls}");
        assert!(to(&[("HTTP_PROXY", "no proxy")], false).is_err());
        assert!(proxies(&both).proxy(true, "no host", 1).is_err());
        let off = Proxies::of(|name| (name == "HTTP_PROXY").then(|| "http://a:1".into()));
        assert!(off.proxy(false, "h", 80).unwrap().is_none());
    }

    #[test]
    fn a_client_heeds_the_same_proxies() {
        let client = |variables: &[(&str, &str)]| {
            builder_with(&proxies(variables), Duration::ZERO, Duration::ZERO).map(|_| ())
        };
        assert_eq!(
            client(&[("HTTP_PROXY", "http://a:1"), ("NO_PROXY", "b")]),
            Ok(())
        );
        assert!(client(&[("HTTP_PROXY", "no proxy")]).is_err());
    }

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
        let builder = builder_with(
            &Proxies::default(),
            Duration::from_secs(5),
            Duration::from_millis(50),
        );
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
