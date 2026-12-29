use super::*;
use crate::settings::otalk::{CustomSchemes, current};

const BAD_URL: &str = "Enter a valid URL without hidden characters.";
const NO_FORWARD: &str = "This link needs a local server forward from its source host.";

#[derive(Clone, Debug, PartialEq, Eq)]
enum Route {
    Download(String),
    Web,
    Forward,
    Custom,
}

pub(crate) struct Request {
    pane: Pane,
    url: String,
    route: Route,
    ask: bool,
}

fn route(raw: &str, local: bool, names: &[&str], schemes: CustomSchemes) -> Result<Route, String> {
    if !clean(raw) || raw.contains('\\') || raw.contains(char::is_whitespace) || raw.len() > 8192 {
        return Err(BAD_URL.into());
    }
    let url = url::Url::parse(raw).map_err(|_| BAD_URL)?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(BAD_URL.into());
    }
    match url.scheme() {
        "file" => {
            if local {
                return Err("Choose a local file in Tracker instead.".into());
            }
            let (authority, path) = crate::links::parse_file_url(raw).ok_or(BAD_URL)?;
            if !clean(&path) || !crate::links::authority_matches_host(authority, names) {
                return Err("The file must be on the source pane’s host.".into());
            }
            Ok(Route::Download(crate::links::canonical_remote_abs_for_rex(&path).ok_or(BAD_URL)?))
        }
        "http" | "https" | "mailto" => {
            if !olo_kit::links::Policy::WebAndMail.allows(raw) {
                return Err(BAD_URL.into());
            }
            let loopback = match url.host() {
                Some(url::Host::Ipv4(ip)) => ip.is_loopback() || ip.is_unspecified(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback() || ip.is_unspecified() || ip.to_ipv4_mapped().is_some_and(|a| a.is_loopback()),
                Some(url::Host::Domain(host)) => {
                    let name = host.trim_end_matches('.');
                    name == "localhost" || name.ends_with(".localhost")
                }
                None => false,
            };
            if local || !loopback {
                return Ok(Route::Web);
            }
            if crate::links::parse_localhost_url(raw).is_none_or(|(_, p, _)| p == 0) {
                return Err(NO_FORWARD.into());
            }
            Ok(Route::Forward)
        }
        "javascript" | "data" | "blob" | "about" | "rex" | "intent" | "shell" | "exec" => Err("Rex can’t open this type of link.".into()),
        _ if schemes == CustomSchemes::Never => Err("Custom links are disabled.".into()),
        _ => Ok(Route::Custom),
    }
}

// The preview list never offers a custom handler or a forwarded port.
pub(super) fn preview_web(raw: &str, local: bool) -> bool {
    (local || raw.split_once(':').is_some_and(|(s, _)| s.eq_ignore_ascii_case("https")))
        && olo_kit::links::Policy::WebOnly.allows(raw)
        && matches!(route(raw, local, &[], CustomSchemes::Never), Ok(Route::Web))
}

impl Pane {
    pub(crate) fn url(&self, url: &str) -> Result<Request, String> {
        self.check()?;
        let (policy, names) = {
            let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let names = if self.on_server { host_known_names_in(&st.hosts, &self.key.host_key) } else { self.info.host.clone().into_iter().collect() };
            let policy = st.settings.policy_for_host(&self.key.host_key, self.local);
            (policy, names)
        };
        if self.caller.is_some() && !policy.allow_open_url {
            return Err(NO_LINKS.into());
        }
        let names = names.iter().map(String::as_str).collect::<Vec<_>>();
        let schemes = current().custom_schemes();
        let route = route(url, self.local, &names, schemes)?;
        let ask = match &route {
            Route::Download(_) => {
                self.shell_method("download_begin")?;
                true
            }
            Route::Forward => {
                if !self.on_server || !policy.allow_localhost_autoforward {
                    return Err(NO_FORWARD.into());
                }
                true
            }
            Route::Web => self.caller.is_some(),
            Route::Custom => schemes == CustomSchemes::Ask,
        };
        Ok(Request { pane: self.clone(), route, url: url.into(), ask })
    }
}

impl Request {
    pub(crate) fn question(&self) -> Option<String> {
        self.ask.then(|| {
            let source = self.pane.destination();
            match &self.route {
                Route::Download(path) => olo_kit::tr!("Download and open this file from {}?\n\n{}", source, path),
                Route::Forward => olo_kit::tr!("Forward the port from {} and open this link?\n\n{}", source, self.url),
                _ => olo_kit::tr!("Open this link from {}?\n\n{}", source, self.url),
            }
        })
    }

    pub(crate) async fn open(self) -> Result<(), String> {
        let again = self.pane.url(&self.url)?;
        if again.route != self.route || !self.ask && again.ask {
            return Err(CHANGED.into());
        }
        let fwd: Option<bridge::LocalhostForwardFn> = match self.route {
            Route::Download(path) => return self.pane.preview(path).await,
            Route::Web | Route::Custom => {
                self.pane.permit.begin()?;
                None
            }
            Route::Forward => {
                let pane = self.pane;
                let raw = self.url.clone();
                Some(Arc::new(move |host, port| {
                    let (pane, raw) = (pane.clone(), raw.clone());
                    Box::pin(async move {
                        pane.url(&raw)?;
                        pane.permit.begin()?;
                        let p = pane.inner.ensure_ephemeral_forward(&pane.key.host_key, &pane.key.session_id, &host, port).await?;
                        pane.url(&raw)?;
                        Ok(p)
                    })
                }))
            }
        };
        bridge::open_remote_pane_url_with_autoforward(&self.url, fwd.is_some(), fwd.as_ref()).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_paths_are_only_downloads_on_the_asking_host() {
        let valid = "file://build/tmp/with%20spaces";
        assert_eq!(route(valid, false, &["build"], CustomSchemes::Ask).unwrap(), Route::Download("/tmp/with spaces".into()));
        for bad in ["file:relative", "file:///tmp/run%0A", "file:///tmp/%E2%80%AEtxt", "file://other/tmp/name", "file:///~/name"] {
            assert!(route(bad, false, &["build"], CustomSchemes::Always).is_err());
        }
        assert!(route("file:///tmp/name", true, &[], CustomSchemes::Always).is_err());
    }

    #[test]
    fn a_remote_loopback_address_never_falls_through_to_a_local_launch() {
        for bad in ["http://127.1:9000", "http://localhost", "http://localhost.:9000", "https://user@localhost:8000", "http://[::ffff:127.0.0.1]:8080"] {
            assert!(route(bad, false, &[], CustomSchemes::Always).is_err());
        }
        assert_eq!(route("http://localhost:9000/a", false, &[], CustomSchemes::Never).unwrap(), Route::Forward);
        assert_eq!(route("https://example.org", false, &[], CustomSchemes::Never).unwrap(), Route::Web);
        assert!(route("editor://project/a", false, &[], CustomSchemes::Never).is_err());
        assert_eq!(route("editor://project/a", false, &[], CustomSchemes::Ask).unwrap(), Route::Custom);
    }
}
