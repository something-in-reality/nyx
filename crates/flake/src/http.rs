//! Requests over HTTP.

use std::{fs::File, io::Read, time::Duration};

use ureq::tls::{RootCerts, TlsConfig};

use crate::{Error, Result, error::IoContext as _, git::Network, url::Url};

#[derive(Debug)]
pub(crate) struct Client(ureq::Agent);

impl Client {
    pub(crate) fn new() -> Self {
        let roots = TlsConfig::builder().root_certs(RootCerts::PlatformVerifier).build();
        let configuration = ureq::Agent::config_builder()
            .user_agent("nyx")
            .tls_config(roots)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(Duration::from_mins(1)))
            .timeout_recv_body(Some(Duration::from_hours(1)))
            .build();
        Self(configuration.new_agent())
    }

    /// The contents at `url`, which may be a file of this machine. The server gets `token` if there is one, but not
    /// another server to which it leads.
    pub(crate) fn get(
        &self,
        url: &str,
        token: Option<&str>,
        network: &Network,
    ) -> Result<Box<dyn Read>> {
        let parsed = Url::parse(url)?;
        if parsed.scheme == "file" {
            let path = parsed.path.join("/");
            return Ok(Box::new(File::open(&path).at(&path)?));
        }
        network.check(url)?;
        let mut request = self.0.get(url);
        if let Some(token) = token {
            request = request.header("Authorization", format!("token {token}"));
        }
        let response = request.call();
        let response = response
            .map_err(|error| Error::Request { url: url.to_owned(), error: Box::new(error) })?;
        Ok(Box::new(response.into_body().into_reader()))
    }
}
