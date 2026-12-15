# webauth

Same-origin browser sign-in for hosted Rust app backends (OpenID Connect redirect mode), ported from [VisiOffice/webauth](https://github.com/VisiOffice/webauth).

## Guarantees

- OpenID Connect authorization code flow with S256 PKCE and `client_secret_basic` at the token endpoint.
- Exact `iss` validation on the authorization response (RFC 9207) and ID token.
- Constant-time ID token `nonce` check, `iat` check, and `email_verified` strictly JSON boolean `true`.
- The browser never sees a token; it holds only opaque, host-only, `HttpOnly` cookies (`__Host-` prefixed and `Secure` in production).
- Identity is `(issuer, subject)`, never `email`.
- Axum 0.8 routes: `/auth/login`, `/auth/signup`, `/auth/callback`, `/api/auth/session`, `/api/auth/logout`, and `/auth/backchannel-logout`.
- OpenID Connect Back-Channel Logout 1.0 (with JTI replay cache) and whole-suite sign-out via the issuer's `/oidc/signout`.
- Same-origin check (`Auth::same_origin`) for unsafe requests, cached `Auth::valid(session_id)` for long-lived responses, and an hourly expired-session sweep (`Auth::close`).
- PostgreSQL session store (`PgStore`, enabled by default via the `postgres` feature) with its own SQLx migrations (`webauth_sessions`, `webauth_migrations`).

## License

Apache License 2.0. See [LICENSE](LICENSE).
