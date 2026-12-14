# Proxy Signing

This page covers the implementation details of how Trusted Server signs and validates
proxy and click URLs. For usage and endpoints, see [First-Party Proxy](/guide/first-party-proxy).

## Signature Generation

Signatures use HMAC-SHA256 with the publisher's `proxy_secret`:

```
1. Reconstruct full URL: tsurl + "?" + the signed query params, in their original
   order (tsurl alone when there are none)
2. Prefix the endpoint label and a newline: "proxy\n<full URL>" for
   /first-party/proxy, "click\n<full URL>" for /first-party/click
3. Encrypt with XChaCha20-Poly1305 (deterministic nonce)
4. Hash encrypted bytes with SHA-256
5. Base64 URL-safe encode (no padding)
6. Result = tstoken
```

The endpoint label binds a signature to the endpoint it was issued for. A URL
signed for `/first-party/proxy`, including every `/first-party/sign` result,
does not validate on `/first-party/click`, and a click URL does not validate on
`/first-party/proxy`. Rewriting the path does not help: each endpoint checks
the signature against its own label, never one taken from the request.

A signed URL always has the same layout:

```
/first-party/{proxy|click}?tsurl=<base>&<p1>=<v1>&…&<pn>=<vn>&tstoken=<token>
```

`tsurl` is the target with its query and fragment removed, exactly as
Trusted Server serializes it. The signed params follow in the target's own
order, then any params the signer adds, such as `tsexp`. Only
`/first-party/proxy-rebuild` sorts params, when it re-signs a click URL.

**Configuration**:

```toml
[publisher]
proxy_secret = "publisher_proxy_secret"
```

The config value is a key in the Trusted Server secret store. Provision a
secure random signing value under `publisher_proxy_secret`; at least 32 random
bytes are recommended.

## Signature Validation

On incoming requests:

```
1. Reject a request target that has a fragment
2. Require tsurl as the first query param and tstoken as the last
3. Require tsurl to be exactly what the signer emits: an absolute http(s) URL
   with a host, no query or fragment, in canonical form
4. Treat every param between tsurl and tstoken as signed, in order
5. Compute expected tstoken over the serving endpoint's label, a newline,
   tsurl and the signed params, using proxy_secret
6. Compare with provided tstoken (constant-time); reject with 403 on mismatch
7. If any signed param is tsexp, the last one must be a Unix time that has not
   passed
```

Any other layout is rejected before the signature check. Because `tsurl` cannot
carry a query, a valid signature fixes the exact list of signed params, and the
`tsexp` that `/first-party/sign` appends cannot be moved out of reach of the
expiry check.

## Security Notes

- Keep the resolved signing value confidential
- Rotate the stored value periodically
- Never expose the resolved value in client-side code
- Use a strong random value of at least 32 characters
