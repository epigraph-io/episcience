# Dependency advisories

`.github/workflows/audit.yml` runs `cargo audit` on every pull request. It is
advisory: the job never blocks a merge, and nothing is ignored, so its step
fails while an advisory below is open. An advisory that has been fixed is held
by the blocking floors in
`crates/episcience-core/tests/dependency_security_floor.rs`.

## Open: no compatible update

None of these is accepted yet. Accepting one is a maintainer decision; it is
then recorded as an `ignore` entry in `.cargo/audit.toml` with its reason. The
last column is what to weigh, not a decision.

| Package | Advisory | Why it cannot move | Exposure here |
|---|---|---|---|
| `curve25519-dalek` 4.1.3 | RUSTSEC-2026-0620 | Fixed only in 5.1.0. `epigraph-auth` and `epigraph-crypto` hold it at 4 through `ed25519-dalek` 2, `x25519-dalek` 2 and `jsonwebtoken` 10, so the kernel has to move first, then the pin | Epigraph #1404 measured none on a stable compiler: the affected AVX-512 backend is compiled only by a nightly one. CI here uses stable; nothing in this repository pins the compiler of a build host |
| `crypto-bigint` 0.5.5 | RUSTSEC-2026-0387 | Fixed in 0.7.6, which needs the elliptic-curve crates that `jsonwebtoken` 12 uses; the kernel's `jsonwebtoken` 10 holds it | Used only for ES256 and ES384 tokens. The kernel's `JwtConfig` accepts EdDSA and HS256 only |
| `rsa` 0.9.10 | RUSTSEC-2023-0071 | Fixed in 0.10.0, which `jsonwebtoken` 12 uses; the kernel's `jsonwebtoken` 10 holds it | The advisory concerns RSA private-key operations. EpiScience has no RSA key |
| `libsqlite3-sys` 0.30.1 | RUSTSEC-2026-0459 | Fixed in 0.39.0; `sqlx` 0.8 requires 0.30 | Never compiled: an optional dependency of `sqlx-sqlite`, which nothing enables (`cargo tree -i libsqlite3-sys --workspace --all-features --target all` prints nothing) |
| `lopdf` 0.31.0 | RUSTSEC-2026-0187 | Fixed in 0.42.0; `printpdf` 0.7 requires 0.31, and later `printpdf` releases replace the drawing API that `notebook_pdf.rs` uses | The advisory concerns parsing a PDF. The server only writes PDFs; the one parse is in a unit test, of a PDF the test made |

`cargo audit` also prints warnings (unmaintained, unsound and yanked crates).
They do not fail it and are not listed here.
