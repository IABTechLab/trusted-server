# Honor GPP consent for Maryland, Indiana, Kentucky and Rhode Island

Trusted Server already evaluates US state GPP sections when deciding whether to create or withdraw an Edge Cookie. Its pinned decoder recognizes sections through Minnesota (23). A string containing Maryland (24), Indiana (25), Kentucky (26), or Rhode Island (27) currently fails header parsing. Publishers using these sections need their CMP's applicable opt-outs to reach the existing cookie decision.

## Design

Use the typed state sections from a corrected version of `iab_gpp`. The decoder must preserve sale and targeted advertising choices from both the IAB Java encoder and the IAB JavaScript core-first encoding. It must distinguish Maryland's optional Global Privacy Control (GPC) signal from the optional sensitive-data consent list used by the other three states. Validate the decoder against reference fixtures before pinning a publicly available dependency.

Extend the existing US section range to 27. For all four states, a sale or targeted advertising opt-out is an explicit refusal. For Maryland, also count an asserted GPC. For Indiana, Kentucky and Rhode Island, also count a refusal in the core known-child consent field. Continue to evaluate only the fields used by the existing Edge Cookie policy. The optional category-specific sensitive-data list and the additional-processing consent field do not independently determine the Edge Cookie decision.

An explicit governing section list limits evaluation to its members. With header fallback, any governing refusal wins over a decoded non-refusal. A decoded governing state with no explicit refusal yields a non-refusal. In a decoded US-state context, an explicit GPP refusal blocks creation and signals withdrawal of a held Edge Cookie. With no governing section, the GPP aggregate is unknown and the remaining consent signals determine the cookie decision. Both posted snapshot paths reject malformed sections. Cookie aggregation skips unreadable sections, and an unknown result alone does not withdraw a cookie. In proxy mode, header-only extraction can now forward the four section IDs when the CMP omits its applicable section list.

Fastly, Cloudflare, Spin and Axum use the shared core logic. The change needs no adapter-specific code, configuration keys, storage changes or consent cookie migration. Deployments pick it up when they upgrade. US National v3 and broader handling of unreadable sections can ship independently.

## Validation

Exercise header-only section extraction, the public GPP decoder and the posted-string validator with reference strings for all four states. For each state check a governing opt-out, an explicit non-opt-out and its other supported refusal fields. Verify Edge Cookie creation and explicit withdrawal decisions and compare an applicable state to an excluded state alongside US National consent. Post a Maryland sale opt-out with a held Edge Cookie and check the expiry header and stored withdrawal. Retain coverage for existing states.

## Review log

- Round 1 clarified the current JavaScript encoding, the posted and cookie failure rules, the proxy header consequence, and the distinction between the GPP aggregate and the final cookie decision.
- Round 2 checked the shared cookie decisions, both posted snapshot validators, proxy header forwarding and the four state mappings. No blocking findings remained.
