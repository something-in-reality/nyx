//! Requests over HTTP.

use std::{fs::File, io::Read, time::Duration};

use crate::{Error, Result, error::IoContext as _, url::Url};

/// The largest answer that is read as a text.
const MAX_TEXT: u64 = 1 << 20;

#[derive(Debug)]
pub(crate) struct Client(ureq::Agent);

impl Client {
    pub(crate) fn new() -> Self {
        let configuration = ureq::Agent::config_builder()
            .user_agent("nix")
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(Duration::from_mins(1)))
            .timeout_recv_body(Some(Duration::from_hours(1)))
            .build();
        Self(configuration.new_agent())
    }

    /// The contents at `url`, which may be a file of this machine.
    pub(crate) fn get(&self, url: &str) -> Result<Box<dyn Read>> {
        let parsed = Url::parse(url)?;
        if parsed.scheme == "file" {
            let path = parsed.path.join("/");
            return Ok(Box::new(File::open(&path).at(&path)?));
        }
        let response = self.request(url, "*/*")?;
        Ok(Box::new(response.into_body().into_reader()))
    }

    /// The text at `url` in the format that `accept` names.
    pub(crate) fn text(&self, url: &str, accept: &str) -> Result<String> {
        let mut response = self.request(url, accept)?;
        let text = response.body_mut().with_config().limit(MAX_TEXT).read_to_string();
        text.map_err(|error| Error::Request { url: url.to_owned(), error: Box::new(error) })
    }

    fn request(&self, url: &str, accept: &str) -> Result<ureq::http::Response<ureq::Body>> {
        let response = self.0.get(url).header("Accept", accept).call();
        response.map_err(|error| Error::Request { url: url.to_owned(), error: Box::new(error) })
    }
}
