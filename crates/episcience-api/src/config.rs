//! Boot-time configuration checks shared by the binaries.
//!
//! Every check here runs BEFORE the database is touched, so a misconfigured
//! process exits at once and never connects, migrates, or starts a worker.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

/// Name of the shared HMAC secret the kernel signs (or signed) access tokens
/// with. With [`JWT_JWKS_VAR`] set it is only the HS256 accept window.
pub const JWT_SECRET_VAR: &str = "EPIGRAPH_JWT_SECRET";

/// The kernel's token-verification keys as a JWK Set: the JSON its HTTP API
/// serves at `/.well-known/jwks.json` once it signs EdDSA
/// (`EPIGRAPH_JWT_SIGNING_KEY` on the kernel). The kernel's MCP server reads
/// the same variable name.
pub const JWT_JWKS_VAR: &str = "EPIGRAPH_JWT_JWKS";

/// Address the REST server binds (an IP literal). Default: loopback.
pub const BIND_ADDR_VAR: &str = "EPISCIENCE_BIND_ADDR";

/// Port the REST server binds. Default: [`DEFAULT_PORT`].
pub const PORT_VAR: &str = "EPISCIENCE_PORT";

/// Historical default REST port when `EPISCIENCE_PORT` is unset.
pub const DEFAULT_PORT: u16 = 8081;

/// The shared token secret, or an error when it is unset or empty, or when
/// the kernel's own `epigraph_auth::assert_production_secret` refuses it: a
/// secret shorter than `epigraph_auth::MIN_SECRET_LEN` bytes, the committed
/// development literal (with quotes or white space around it too), a blank one,
/// one with fewer than `epigraph_auth::MIN_SECRET_DISTINCT_BYTES` different
/// bytes, or a text shorter than `epigraph_auth::MIN_SECRET_PERIOD` bytes over
/// and over.
///
/// There is deliberately NO fallback and NO opt-out: a process without a real
/// secret must not start, rather than verify tokens against a guessable or
/// publicly known key. The kernel MCP server applies the same function to the
/// same shared secret with no opt-out.
pub fn require_jwt_secret(value: Option<String>) -> Result<Vec<u8>, String> {
    let secret = match value {
        Some(s) if !s.is_empty() => s.into_bytes(),
        _ => {
            return Err(format!(
                "{JWT_SECRET_VAR} must be set: EpiScience verifies kernel-minted access tokens \
                 with it (or by the kernel's public keys, {JWT_JWKS_VAR}) and has no development \
                 fallback"
            ))
        }
    };
    epigraph_auth::assert_production_secret(&secret)
        .map_err(|e| format!("{JWT_SECRET_VAR} is refused: {e}"))?;
    Ok(secret)
}

/// The access-token verifier of the REST and MCP servers, from the
/// [`JWT_JWKS_VAR`] and [`JWT_SECRET_VAR`] values, built as the kernel's MCP
/// server builds its own (`epigraph-mcp`'s `bearer_jwt_config`):
///
/// * a JWK Set: verify-only by the kernel's Ed25519 public keys
///   (`JwtConfig::verifier_from_jwks`: no key that mints anything), plus the
///   HS256 accept window (`with_hs256_accept`) while the secret is still set,
///   for tokens the kernel minted before it signed EdDSA. Close the window by
///   removing the secret;
/// * the secret alone: HS256 with it, the configuration until the kernel
///   publishes a JWK Set.
///
/// A set secret is held to [`require_jwt_secret`] either way; neither set is
/// refused with that function's message (no fallback). An empty value counts
/// as unset.
///
/// # Errors
/// A refusal naming the variable.
pub fn jwt_verifier(
    jwks: Option<String>,
    secret: Option<String>,
) -> Result<epigraph_auth::JwtConfig, String> {
    use epigraph_auth::JwtConfig;
    let secret = secret.filter(|s| !s.is_empty());
    let Some(jwks) = jwks.filter(|j| !j.trim().is_empty()) else {
        return require_jwt_secret(secret).map(|s| JwtConfig::from_secret(&s));
    };
    let verifier = JwtConfig::verifier_from_jwks(&jwks)
        .map_err(|e| format!("{JWT_JWKS_VAR} is refused: {e}"))?;
    Ok(match secret {
        Some(secret) => verifier.with_hs256_accept(&require_jwt_secret(Some(secret))?),
        None => verifier,
    })
}

/// The Ed25519 seed (64 hex digits) the REST and MCP servers sign the
/// observations they record with. Both hold the SAME value, so one agent is
/// their signer.
pub const SIGNING_KEY_VAR: &str = "EPISCIENCE_SIGNING_KEY";

/// What an observation is answered with while [`SIGNING_KEY_VAR`] is unset.
pub const SIGNING_KEY_MISSING: &str =
    "observations cannot be recorded: this server has no signing key (EPISCIENCE_SIGNING_KEY)";

/// The signer from the [`SIGNING_KEY_VAR`] value: `None` when unset or empty
/// (the server runs, and refuses observations rather than storing them
/// unsigned).
///
/// # Errors
/// A set value that is not 64 hex digits, or is all zeros. Never contains the
/// value.
pub fn signing_key(value: Option<String>) -> Result<Option<epigraph_crypto::AgentSigner>, String> {
    let Some(raw) = value.filter(|v| !v.trim().is_empty()) else {
        return Ok(None);
    };
    let mut seed = [0u8; 32];
    hex::decode_to_slice(raw.trim(), &mut seed).map_err(|_| {
        format!("{SIGNING_KEY_VAR} is refused: it must be 64 hex digits (openssl rand -hex 32)")
    })?;
    if seed == [0u8; 32] {
        return Err(format!("{SIGNING_KEY_VAR} is refused: the all-zero key"));
    }
    epigraph_crypto::AgentSigner::from_bytes(&seed)
        .map(Some)
        .map_err(|_| format!("{SIGNING_KEY_VAR} is refused: not an Ed25519 seed"))
}

/// `true` for every spelling of the all-interfaces address: `0.0.0.0`, `::`
/// and the IPv4-mapped `::ffff:0.0.0.0` (an `AF_INET6` socket bound to the
/// latter listens on every IPv4 interface). The address is canonicalised
/// first, so an IPv4-mapped IPv6 literal is judged as the IPv4 address it
/// maps.
#[must_use]
pub fn is_wildcard(ip: IpAddr) -> bool {
    ip.to_canonical().is_unspecified()
}

/// The REST listen address from `EPISCIENCE_BIND_ADDR` and `EPISCIENCE_PORT`.
///
/// The address defaults to `127.0.0.1` and must be an IP literal. Every
/// spelling of the wildcard address ([`is_wildcard`]) is REFUSED: binding every
/// interface is never the intended exposure. A deployment that must be
/// reachable from a specific non-loopback interface names that interface's
/// address. An IPv4-mapped IPv6 literal is bound as the IPv4 address it maps.
pub fn rest_bind_addr(bind: Option<&str>, port: Option<&str>) -> Result<SocketAddr, String> {
    let ip = match bind.map(str::trim).filter(|s| !s.is_empty()) {
        None => IpAddr::V4(Ipv4Addr::LOCALHOST),
        Some(raw) => raw
            .parse::<IpAddr>()
            .map_err(|_| format!("{BIND_ADDR_VAR}={raw} is not an IP address"))?,
    };
    // `is_wildcard` is the one place the wildcard judgement canonicalises.
    if is_wildcard(ip) {
        return Err(format!(
            "{BIND_ADDR_VAR}={ip} is refused: binding every interface is not allowed; \
             use 127.0.0.1 (the default) or the specific address a client needs"
        ));
    }
    let port = match port.map(str::trim).filter(|s| !s.is_empty()) {
        None => DEFAULT_PORT,
        Some(raw) => raw
            .parse::<u16>()
            .map_err(|_| format!("{PORT_VAR}={raw} is not a port number"))?,
    };
    Ok(SocketAddr::new(ip.to_canonical(), port))
}

/// Streamable-HTTP listen spec of the MCP binary (`host:port` or
/// `unix:/abs/path`); unset means stdio.
pub const LISTEN_VAR: &str = "EPISCIENCE_LISTEN";

/// Development opt-out of bearer authentication on the MCP HTTP transport.
pub const ALLOW_UNAUTHENTICATED_VAR: &str = "EPISCIENCE_ALLOW_UNAUTHENTICATED_HTTP";

/// Boot check of the MCP `EPISCIENCE_LISTEN` spec.
///
/// - `unix:/abs/path` is always accepted (filesystem permissions gate it).
/// - Otherwise the spec must be `<IP literal>:<port>` (IPv6 in brackets) or
///   `localhost:<port>`. Any other host name is refused, because what it
///   resolves to is not visible here.
/// - Every spelling of the wildcard address ([`is_wildcard`]) is refused, as
///   for the REST bind.
/// - With the development opt-out (`allow_unauthenticated`), only a loopback
///   address, `localhost` or a unix socket is accepted: an unauthenticated
///   listener never faces another interface.
///
///   This is LOOSER than the kernel's `epigraph-mcp`, which allows its
///   unauthenticated mode on a unix socket only and refuses loopback TCP
///   (a browser page can reach loopback TCP through DNS rebinding). It is
///   accepted here because the opt-out attaches no caller: such a page could
///   only initialize and list tools, never call one.
pub fn mcp_listen_guard(listen: &str, allow_unauthenticated: bool) -> Result<(), String> {
    if listen.starts_with("unix:") {
        return Ok(());
    }
    let loopback = match listen.parse::<SocketAddr>() {
        Ok(addr) => {
            if is_wildcard(addr.ip()) {
                return Err(format!(
                    "{LISTEN_VAR}={listen} is refused: binding every interface is not \
                     allowed; use 127.0.0.1:<port>, a specific address, or unix:/abs/path"
                ));
            }
            addr.ip().to_canonical().is_loopback()
        }
        Err(_) => match listen.rsplit_once(':') {
            Some(("localhost", port)) if port.parse::<u16>().is_ok() => true,
            _ => {
                return Err(format!(
                    "{LISTEN_VAR}={listen} is refused: use <IP literal>:<port>, \
                     localhost:<port> or unix:/abs/path"
                ))
            }
        },
    };
    if allow_unauthenticated && !loopback {
        return Err(format!(
            "{LISTEN_VAR}={listen} is refused with {ALLOW_UNAUTHENTICATED_VAR}: an \
             unauthenticated listener must be loopback or a unix socket"
        ));
    }
    Ok(())
}

/// Extra `Host` values the MCP TCP listener serves, comma-separated
/// hostnames or `host:port` authorities: the names clients reach the listener
/// by besides loopback and its own listen address (a reverse proxy's public
/// name, a container network's service name). rmcp refuses any other `Host`
/// with 403 (its DNS-rebinding guard). Ignored on a unix socket, which has no
/// `Host` check.
pub const MCP_ALLOWED_HOSTS_VAR: &str = "EPISCIENCE_MCP_ALLOWED_HOSTS";

/// Split [`MCP_ALLOWED_HOSTS_VAR`] into its entries (trimmed; empty entries,
/// e.g. from a trailing comma, dropped).
#[must_use]
pub fn mcp_allowed_hosts(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(str::to_string)
        .collect()
}

/// Deploy-transition switch of the MCP listener: whether `tools/call` also
/// accepts a KERNEL-audience bearer (`aud = epigraph-api`) besides the
/// `episcience`-audience token the kernel gateway obtains by token exchange.
/// Unset, empty or `0`/`false`/`off` -> strict (the default and the end
/// state); `1`/`true`/`on` -> admit, only while the deployed gateway still
/// forwards the caller's kernel token. Discovery (`initialize`,
/// `tools/list`) accepts a kernel-audience bearer either way.
pub const KERNEL_AUDIENCE_ON_CALL_VAR: &str = "EPISCIENCE_MCP_ACCEPT_KERNEL_AUDIENCE_ON_CALL";

/// Parse [`KERNEL_AUDIENCE_ON_CALL_VAR`] (case-insensitive, trimmed). Any
/// other value is REFUSED, so a typo stops the boot instead of picking a mode.
pub fn kernel_audience_on_call(
    raw: Option<&str>,
) -> Result<crate::mcp::http::KernelAudienceOnCall, String> {
    use crate::mcp::http::KernelAudienceOnCall;
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(KernelAudienceOnCall::Refuse),
        Some(v) => match v.to_ascii_lowercase().as_str() {
            "0" | "false" | "off" => Ok(KernelAudienceOnCall::Refuse),
            "1" | "true" | "on" => Ok(KernelAudienceOnCall::Admit),
            _ => Err(format!(
                "{KERNEL_AUDIENCE_ON_CALL_VAR}={v} is not one of 1/true/on (admit kernel-audience \
                 tokens on tools/call during the token-exchange transition) or 0/false/off \
                 (strict, the default)"
            )),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Kills: a malformed key read as unset (observations silently off), an
    // all-zero key accepted, and a refusal that prints the key.
    #[test]
    fn the_signing_key_is_a_hex_seed_or_unset_and_is_never_echoed() {
        assert!(signing_key(None).unwrap().is_none());
        assert!(signing_key(Some("  ".into())).unwrap().is_none());
        let hex_seed = "a7".repeat(32);
        assert_eq!(
            signing_key(Some(format!(" {hex_seed}\n")))
                .unwrap()
                .unwrap()
                .public_key(),
            epigraph_crypto::AgentSigner::from_bytes(&[0xa7; 32])
                .unwrap()
                .public_key()
        );
        for bad in ["a7a7", &"zz".repeat(32), &"00".repeat(32), &"a7".repeat(33)] {
            let e = signing_key(Some(bad.to_string())).expect_err(bad);
            assert!(e.contains(SIGNING_KEY_VAR) && !e.contains(bad), "{e}");
        }
    }

    // Kills: a switch that defaults on, reads a typo as either mode, or
    // ignores case/whitespace inconsistently with the other boot switches.
    #[test]
    fn kernel_audience_switch_defaults_strict_and_refuses_typos() {
        use crate::mcp::http::KernelAudienceOnCall::{Admit, Refuse};
        assert_eq!(kernel_audience_on_call(None), Ok(Refuse));
        assert_eq!(kernel_audience_on_call(Some("  ")), Ok(Refuse));
        for off in ["0", "false", "OFF", " off "] {
            assert_eq!(kernel_audience_on_call(Some(off)), Ok(Refuse), "{off}");
        }
        for on in ["1", "true", "On", " TRUE "] {
            assert_eq!(kernel_audience_on_call(Some(on)), Ok(Admit), "{on}");
        }
        for typo in ["yes", "2", "admit", "ture"] {
            let e = kernel_audience_on_call(Some(typo)).expect_err(typo);
            assert!(e.contains(KERNEL_AUDIENCE_ON_CALL_VAR), "{e}");
        }
    }

    // Kills: an empty entry (a trailing comma) reaching rmcp's allowlist, or
    // untrimmed entries that would never match a Host header.
    #[test]
    fn allowed_hosts_are_split_trimmed_and_never_empty() {
        assert!(mcp_allowed_hosts(None).is_empty());
        assert!(mcp_allowed_hosts(Some(" , ")).is_empty());
        assert_eq!(
            mcp_allowed_hosts(Some(" episcience.internal , proxy.example:8443,")),
            vec![
                "episcience.internal".to_string(),
                "proxy.example:8443".to_string()
            ]
        );
    }

    #[test]
    fn bind_defaults_to_loopback_and_refuses_wildcards() {
        assert_eq!(
            rest_bind_addr(None, Some("8092")).unwrap(),
            "127.0.0.1:8092".parse().unwrap()
        );
        assert_eq!(rest_bind_addr(None, None).unwrap().port(), DEFAULT_PORT);
        for wildcard in [
            "0.0.0.0",
            "::",
            "0:0:0:0:0:0:0:0",
            "::ffff:0.0.0.0",
            "0:0:0:0:0:ffff:0:0",
        ] {
            let err = rest_bind_addr(Some(wildcard), Some("8092")).unwrap_err();
            assert!(err.contains("refused"), "{wildcard}: {err}");
        }
        // An IPv4-mapped loopback is loopback, bound as the IPv4 address.
        assert_eq!(
            rest_bind_addr(Some("::ffff:127.0.0.1"), Some("8092")).unwrap(),
            "127.0.0.1:8092".parse().unwrap()
        );
        // A specific non-loopback address is allowed.
        assert_eq!(
            rest_bind_addr(Some("192.0.2.10"), Some("8092")).unwrap(),
            "192.0.2.10:8092".parse().unwrap()
        );
        assert_eq!(
            rest_bind_addr(Some("::1"), Some("8092")).unwrap(),
            "[::1]:8092".parse().unwrap()
        );
        assert!(rest_bind_addr(Some("localhost"), None).is_err());
        assert!(rest_bind_addr(None, Some("eighty")).is_err());
    }

    /// The shortest secret the kernel's rule admits: every byte differs.
    fn varied_secret() -> String {
        (b'A'..)
            .take(epigraph_auth::MIN_SECRET_LEN)
            .map(char::from)
            .collect()
    }

    // Kills: a JWK Set ignored (or its secret's strength rule skipped), a
    // malformed JWK Set silently falling back to the secret, and a process
    // that boots with neither.
    #[test]
    fn the_verifier_takes_the_jwks_with_the_secret_as_its_accept_window() {
        let kernel = epigraph_auth::JwtConfig::from_ed25519_seed(&[9; 32]);
        let jwks = serde_json::to_string(&kernel.jwks()).unwrap();
        let strong = varied_secret();

        let only = jwt_verifier(Some(jwks.clone()), None).unwrap();
        assert!(!only.accepts_hs256() && only.signing_algorithm().is_none());
        let window = jwt_verifier(Some(jwks.clone()), Some(strong.clone())).unwrap();
        assert!(window.accepts_hs256() && window.signing_algorithm().is_none());
        let legacy = jwt_verifier(Some("  ".to_string()), Some(strong)).unwrap();
        assert!(legacy.accepts_hs256(), "an empty JWK Set is unset");

        let weak = jwt_verifier(Some(jwks), Some("short".to_string()))
            .err()
            .expect("refused");
        assert!(weak.contains(JWT_SECRET_VAR), "{weak}");
        for bad in ["not json", r#"{"keys": []}"#] {
            let err = jwt_verifier(Some(bad.to_string()), Some(varied_secret()))
                .err()
                .expect("refused");
            assert!(
                err.contains(&format!("{JWT_JWKS_VAR} is refused")),
                "{bad}: {err}"
            );
        }
        let none = jwt_verifier(None, Some(String::new()))
            .err()
            .expect("refused");
        assert!(none.contains("EPIGRAPH_JWT_SECRET must be set"), "{none}");
        assert!(none.contains(JWT_JWKS_VAR), "{none}");
    }

    #[test]
    fn secret_is_required_strong_and_never_defaulted() {
        assert!(require_jwt_secret(None).is_err());
        assert!(require_jwt_secret(Some(String::new())).is_err());
        let short = "x".repeat(epigraph_auth::MIN_SECRET_LEN - 1);
        assert!(require_jwt_secret(Some(short))
            .unwrap_err()
            .contains("bytes"));
        let dev = String::from_utf8(epigraph_auth::DEV_JWT_SECRET.to_vec()).unwrap();
        assert!(require_jwt_secret(Some(dev))
            .unwrap_err()
            .contains("committed dev literal"));
        let ok = varied_secret();
        assert_eq!(
            require_jwt_secret(Some(ok.clone())).unwrap(),
            ok.into_bytes()
        );
    }

    /// A secret of the right length that repeats one character, or a short
    /// text, is refused, and the refusal does not show it. Kills: a strength
    /// rule that looks at the length alone.
    #[test]
    fn a_secret_that_repeats_itself_is_refused() {
        for (secret, says) in [
            ("k".repeat(64), "different"),
            ("abcdefgh".repeat(8), "repeated"),
        ] {
            let err = require_jwt_secret(Some(secret.clone())).unwrap_err();
            assert!(err.contains(JWT_SECRET_VAR) && err.contains(says), "{err}");
            assert!(!err.contains(&secret[..8]), "{err}");
        }
    }

    #[test]
    fn mcp_listen_refuses_wildcards_and_unauthenticated_non_loopback() {
        // Accepted with authentication on.
        for ok in [
            "127.0.0.1:8093",
            "[::1]:8093",
            "[::ffff:127.0.0.1]:8093",
            "localhost:8093",
            "192.0.2.10:8093",
            "unix:/run/episcience/mcp.sock",
        ] {
            assert!(mcp_listen_guard(ok, false).is_ok(), "{ok}");
        }
        // Every wildcard spelling is refused, with or without the opt-out.
        for wildcard in [
            "0.0.0.0:8093",
            "[::]:8093",
            "[::ffff:0.0.0.0]:8093",
            "[0:0:0:0:0:ffff:0:0]:8093",
        ] {
            for opt_out in [false, true] {
                let err = mcp_listen_guard(wildcard, opt_out).unwrap_err();
                assert!(err.contains("every interface"), "{wildcard}: {err}");
            }
        }
        // A host name other than localhost is refused.
        assert!(mcp_listen_guard("example.org:8093", false).is_err());
        assert!(mcp_listen_guard("localhost:port", false).is_err());
        // The opt-out is accepted only on loopback or a unix socket.
        for ok in [
            "127.0.0.1:8093",
            "[::1]:8093",
            "localhost:8093",
            "unix:/tmp/m.sock",
        ] {
            assert!(mcp_listen_guard(ok, true).is_ok(), "{ok}");
        }
        let err = mcp_listen_guard("192.0.2.10:8093", true).unwrap_err();
        assert!(err.contains(ALLOW_UNAUTHENTICATED_VAR), "{err}");
    }
}

/// A process-environment variable as every boot check reads it: `None` only
/// when the variable is UNSET. A set value that is not UTF-8 is kept, lossily
/// converted (`U+FFFD` for the invalid bytes), so a refusal keyed on presence
/// refuses it and a parser of the value rejects it; `std::env::var(..).ok()`
/// would read it as unset and let it through.
#[must_use]
pub fn env_value(name: &str) -> Option<String> {
    std::env::var_os(name).map(|v| v.to_string_lossy().into_owned())
}

/// Variables whose presence makes EVERY EpiScience binary refuse to start
/// (E1h): the retired service client's credentials and token, and the
/// retired service identity. Nothing reads them any more (the service client
/// and its code are deleted; every write acts as the calling or job
/// principal), so one left in a unit environment is a stale credential that
/// writes the kernel with no principal (D-M5), or a unit that predates the
/// tenancy port. Judged on presence (even empty, even not UTF-8), before any
/// other check.
pub const RETIRED_SERVICE_VARS: [&str; 4] = [
    "EPIGRAPH_CLIENT_ID",
    "EPIGRAPH_CLIENT_SECRET",
    "EPIGRAPH_SERVICE_TOKEN",
    "EPIGRAPH_SERVICE_AGENT_ID",
];

/// Variables nothing reads any more and whose presence is harmless (a
/// switch for a deleted component, the retired client's endpoint): a
/// binary that finds one WARNS once, naming it, and carries on.
/// `EPISCIENCE_INPROCESS_WORKER` is harmless only while it says OFF: the REST
/// server refuses to start when it asks for the runner
/// ([`inprocess_worker_off`]).
pub const RETIRED_HARMLESS_VARS: [&str; 2] = [INPROCESS_WORKER_VAR, "EPIGRAPH_API_URL"];

/// The retired switch for the REST server's in-process synthesis runner.
/// The runner is deleted (E1h) and `episcience-worker` is the only runner, so
/// the value is never acted on; it is still judged so that a unit (or a
/// rollback step written for the older binaries) that ASKS for the runner
/// stops the server loudly instead of booting with no runner while jobs sit
/// queued.
pub const INPROCESS_WORKER_VAR: &str = "EPISCIENCE_INPROCESS_WORKER";

/// Check [`INPROCESS_WORKER_VAR`] for the REST server: unset, empty or
/// `0`/`false`/`off` (case-insensitive) -> `Ok` (a set value is then only a
/// harmless leftover, warned about); `1`/`true`/`on` -> REFUSED (the runner is
/// retired; run `episcience-worker`); anything else -> REFUSED (a typo, or a
/// value that is not UTF-8).
pub fn inprocess_worker_off(raw: Option<&str>) -> Result<(), String> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(()),
        Some(v) => match v.to_ascii_lowercase().as_str() {
            "0" | "false" | "off" => Ok(()),
            "1" | "true" | "on" => Err(format!(
                "{INPROCESS_WORKER_VAR}={v}: the in-process synthesis runner is retired; run \
                 episcience-worker (the only runner) and remove the variable"
            )),
            _ => Err(format!(
                "{INPROCESS_WORKER_VAR}={v} is not one of 0/false/off (the in-process runner is \
                 retired; run episcience-worker)"
            )),
        },
    }
}

/// The boot refusal every binary runs first: `Err` naming the first of
/// [`RETIRED_SERVICE_VARS`] that is set (through `get`: the process
/// environment in production, a map in tests), and `binary`.
pub fn refuse_retired_service_vars(
    binary: &str,
    get: impl Fn(&str) -> Option<String>,
) -> Result<(), String> {
    for var in RETIRED_SERVICE_VARS {
        if get(var).is_some() {
            return Err(format!(
                "{var} is set: {binary} refuses to start with a retired service-client or \
                 service-identity variable in its environment (nothing reads it; every write \
                 acts as the calling or job principal). Remove it from the unit environment"
            ));
        }
    }
    Ok(())
}

/// The [`RETIRED_HARMLESS_VARS`] that are set, for the one-line boot warning.
#[must_use]
pub fn retired_harmless_vars_set(get: impl Fn(&str) -> Option<String>) -> Vec<&'static str> {
    RETIRED_HARMLESS_VARS
        .into_iter()
        .filter(|v| get(v).is_some())
        .collect()
}

/// The DSN variable the REST and MCP servers read: the `episcience_app`
/// application login (the unit's `EnvironmentFile`; neither binary loads a
/// `.env` file).
pub const REQUEST_DATABASE_URL_VAR: &str = "DATABASE_URL";

/// Variables whose presence makes the REST and MCP servers refuse to start:
/// a privileged DSN of any kind (the kernel maintenance DSN, the EpiScience
/// migration owner's), and the DSNs of the OTHER EpiScience logins: the
/// maintenance login's (it holds the cross-owner maintenance definers: the
/// narrowing sweep and the backfill) and the worker's (it holds the queue
/// definers). A request-serving process holds its own login only, exactly as
/// the worker refuses `DATABASE_URL`.
pub const REQUEST_FORBIDDEN_VARS: [&str; 4] = [
    "MAINTENANCE_DATABASE_URL",
    "EPISCIENCE_MIGRATION_DATABASE_URL",
    "EPISCIENCE_MAINT_DATABASE_URL",
    "EPISCIENCE_WORKER_DATABASE_URL",
];

/// The request DSN, or the refusal: any of [`REQUEST_FORBIDDEN_VARS`] set
/// (even empty), or [`REQUEST_DATABASE_URL_VAR`] unset or empty. The DSN's
/// ROLE is judged after connecting (`EpiscienceDb::connect` refuses a
/// superuser, BYPASSRLS or maintenance-member session).
pub fn request_database_url(
    binary: &str,
    get: impl Fn(&str) -> Option<String>,
) -> Result<String, String> {
    for var in REQUEST_FORBIDDEN_VARS {
        if get(var).is_some() {
            return Err(format!(
                "{var} is set: {binary} refuses to start with a privileged DSN in its \
                 environment (remove it from the unit environment)"
            ));
        }
    }
    match get(REQUEST_DATABASE_URL_VAR) {
        Some(u) if !u.trim().is_empty() => Ok(u),
        _ => Err(format!(
            "{REQUEST_DATABASE_URL_VAR} must name the episcience_app login's DSN"
        )),
    }
}

/// The DSN variable `episcience-worker` reads (the `episcience_worker`
/// application login). It reads no other DSN variable.
pub const WORKER_DATABASE_URL_VAR: &str = "EPISCIENCE_WORKER_DATABASE_URL";

/// Variables whose presence makes `episcience-worker` refuse to start: a
/// privileged DSN of any kind (the kernel maintenance DSN, the EpiScience
/// migration owner's) and the DSNs of the OTHER EpiScience logins: the
/// request login's `DATABASE_URL` (in the checkout's file it is a superuser
/// DSN) and the maintenance login's (it holds the cross-owner maintenance
/// definers). Each process holds its own login only, as the request servers
/// and `episcience-maint` do. (The retired service-client variables are
/// refused by every binary: [`RETIRED_SERVICE_VARS`].)
pub const WORKER_FORBIDDEN_VARS: [&str; 4] = [
    "MAINTENANCE_DATABASE_URL",
    "EPISCIENCE_MIGRATION_DATABASE_URL",
    "EPISCIENCE_MAINT_DATABASE_URL",
    "DATABASE_URL",
];

/// The DSN variable `episcience-maint` reads (the `episcience_maint` login).
pub const MAINT_DATABASE_URL_VAR: &str = "EPISCIENCE_MAINT_DATABASE_URL";

/// Variables whose presence makes `episcience-maint` refuse to start: a
/// privileged DSN (the kernel maintenance DSN, the EpiScience migration
/// owner's) and the DSNs of the OTHER EpiScience logins: the request login's
/// `DATABASE_URL` and the worker's (it holds the queue definers).
pub const MAINT_FORBIDDEN_VARS: [&str; 4] = [
    "DATABASE_URL",
    "EPISCIENCE_MIGRATION_DATABASE_URL",
    "MAINTENANCE_DATABASE_URL",
    "EPISCIENCE_WORKER_DATABASE_URL",
];

/// The worker's DSN, or the refusal: any of [`WORKER_FORBIDDEN_VARS`] set
/// (even empty), or [`WORKER_DATABASE_URL_VAR`] unset or empty. `get` reads
/// one variable (the process environment in production, a map in tests).
pub fn worker_database_url(get: impl Fn(&str) -> Option<String>) -> Result<String, String> {
    for var in WORKER_FORBIDDEN_VARS {
        if get(var).is_some() {
            return Err(format!(
                "{var} is set: episcience-worker refuses to start with it (remove it from the \
                 unit environment)"
            ));
        }
    }
    match get(WORKER_DATABASE_URL_VAR) {
        Some(u) if !u.trim().is_empty() => Ok(u),
        _ => Err(format!(
            "{WORKER_DATABASE_URL_VAR} must name the episcience_worker login's DSN"
        )),
    }
}

#[cfg(test)]
mod worker_config_tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |k| m.get(k).cloned()
    }

    /// Each forbidden variable, even EMPTY, refuses the worker and is named in
    /// the refusal. Kills: dropping one entry, or testing for a non-empty
    /// value only.
    #[test]
    fn every_forbidden_variable_refuses_the_worker_even_when_empty() {
        for var in WORKER_FORBIDDEN_VARS {
            for value in ["x", ""] {
                let e = worker_database_url(env(&[
                    (WORKER_DATABASE_URL_VAR, "postgres://w@h/d"),
                    (var, value),
                ]))
                .expect_err(var);
                assert!(e.contains(var), "{e}");
            }
        }
        for var in [
            "MAINTENANCE_DATABASE_URL",
            "EPISCIENCE_MIGRATION_DATABASE_URL",
            "EPISCIENCE_MAINT_DATABASE_URL",
            "DATABASE_URL",
        ] {
            assert!(WORKER_FORBIDDEN_VARS.contains(&var), "{var}");
        }
    }

    /// Every DSN variable of another EpiScience login, and every privileged
    /// one, is refused by each process that does not own it: no process
    /// boots holding a second login. Kills: dropping any entry from any of
    /// the three lists (the reviewer's D3 mirror cases included).
    #[test]
    fn each_process_refuses_every_other_logins_dsn_variable() {
        const PRIVILEGED: [&str; 2] = [
            "MAINTENANCE_DATABASE_URL",
            "EPISCIENCE_MIGRATION_DATABASE_URL",
        ];
        let lists: [(&str, &str, &[&str]); 3] = [
            ("request", REQUEST_DATABASE_URL_VAR, &REQUEST_FORBIDDEN_VARS),
            ("worker", WORKER_DATABASE_URL_VAR, &WORKER_FORBIDDEN_VARS),
            ("maint", MAINT_DATABASE_URL_VAR, &MAINT_FORBIDDEN_VARS),
        ];
        for (who, own, forbidden) in lists {
            assert!(!forbidden.contains(&own), "{who} refuses its own DSN");
            for (_, other, _) in lists.iter().filter(|(_, o, _)| *o != own) {
                assert!(forbidden.contains(other), "{who} must refuse {other}");
            }
            for p in PRIVILEGED {
                assert!(forbidden.contains(&p), "{who} must refuse {p}");
            }
        }
    }

    /// Only the dedicated variable is read; unset or blank is refused.
    #[test]
    fn the_worker_reads_only_its_own_dsn_variable() {
        assert_eq!(
            worker_database_url(env(&[(WORKER_DATABASE_URL_VAR, "postgres://w@h/d")])).unwrap(),
            "postgres://w@h/d"
        );
        assert!(worker_database_url(env(&[])).is_err());
        assert!(worker_database_url(env(&[(WORKER_DATABASE_URL_VAR, "  ")])).is_err());
    }

    /// T-H1 (unit half): each retired service-client or service-identity
    /// variable, even EMPTY, is refused and named with the binary; both the
    /// brief's variables are on the list; none set passes. Kills: dropping an
    /// entry (a stale credential would boot silently), or testing for a
    /// non-empty value only.
    #[test]
    fn every_retired_service_variable_refuses_boot_even_when_empty() {
        for var in ["EPIGRAPH_CLIENT_ID", "EPIGRAPH_SERVICE_AGENT_ID"] {
            assert!(RETIRED_SERVICE_VARS.contains(&var), "{var}");
        }
        for var in RETIRED_SERVICE_VARS {
            for value in ["x", ""] {
                let e = refuse_retired_service_vars("episcience-x", env(&[(var, value)]))
                    .expect_err(var);
                assert!(e.contains(var) && e.contains("episcience-x"), "{e}");
            }
        }
        assert_eq!(refuse_retired_service_vars("x", env(&[])), Ok(()));
        // The harmless leftovers are not retired SERVICE variables: this
        // shared refusal never names them (the server judges its runner
        // switch's value itself, `inprocess_worker_off`), and a set one is
        // listed for the boot warning.
        assert_eq!(
            refuse_retired_service_vars("x", env(&[("EPISCIENCE_INPROCESS_WORKER", "1")])),
            Ok(())
        );
        assert_eq!(
            retired_harmless_vars_set(env(&[("EPISCIENCE_INPROCESS_WORKER", "0")])),
            vec!["EPISCIENCE_INPROCESS_WORKER"]
        );
        for var in RETIRED_HARMLESS_VARS {
            assert!(!RETIRED_SERVICE_VARS.contains(&var), "{var}");
        }
    }

    /// Unset, empty or off passes; asking for the retired runner is refused
    /// and points at `episcience-worker`, and so is a typo. Kills: the
    /// switch treated as a harmless leftover whatever its value (a unit or
    /// rollback step that asks for the runner would boot a server with no
    /// runner), and accepting an unknown value.
    #[test]
    fn the_inprocess_switch_is_off_and_asking_for_the_runner_refuses_boot() {
        assert_eq!(inprocess_worker_off(None), Ok(()));
        assert_eq!(inprocess_worker_off(Some("")), Ok(()));
        for off in ["0", "false", "Off", " 0 "] {
            assert_eq!(inprocess_worker_off(Some(off)), Ok(()), "{off}");
        }
        for on in ["1", "true", "ON"] {
            let e = inprocess_worker_off(Some(on)).expect_err(on);
            assert!(e.contains("episcience-worker"), "{e}");
        }
        for typo in ["no", "2", "x\u{fffd}"] {
            let e = inprocess_worker_off(Some(typo)).expect_err(typo);
            assert!(e.contains(INPROCESS_WORKER_VAR), "{e}");
        }
    }

    /// Each privileged or foreign-login DSN variable, even EMPTY, refuses the
    /// request servers and is named; `DATABASE_URL` is required. Kills:
    /// dropping the `MAINTENANCE_DATABASE_URL` refusal (brief E1g requirement
    /// 4), dropping the maintenance or worker login's variable (a request
    /// process would boot holding the cross-owner maintenance definers or the
    /// queue definers), or testing for a non-empty value only.
    #[test]
    fn request_servers_refuse_a_privileged_dsn_variable() {
        for var in REQUEST_FORBIDDEN_VARS {
            for value in ["x", ""] {
                let e = request_database_url(
                    "episcience-server",
                    env(&[(REQUEST_DATABASE_URL_VAR, "postgres://a@h/d"), (var, value)]),
                )
                .expect_err(var);
                assert!(e.contains(var) && e.contains("episcience-server"), "{e}");
            }
        }
        for var in [
            "MAINTENANCE_DATABASE_URL",
            "EPISCIENCE_MIGRATION_DATABASE_URL",
            WORKER_DATABASE_URL_VAR,
            "EPISCIENCE_MAINT_DATABASE_URL",
        ] {
            assert!(REQUEST_FORBIDDEN_VARS.contains(&var), "{var}");
        }
        assert_eq!(
            request_database_url("x", env(&[(REQUEST_DATABASE_URL_VAR, "postgres://a@h/d")]))
                .unwrap(),
            "postgres://a@h/d"
        );
        assert!(request_database_url("x", env(&[])).is_err());
        assert!(request_database_url("x", env(&[(REQUEST_DATABASE_URL_VAR, " ")])).is_err());
    }
}
