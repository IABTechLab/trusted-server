# Bound posted GPP validation

Both snapshot endpoints accept up to 8,192 bytes of GPP. Expanding each
encoded vendor range independently can consume hundreds of megabytes before
a snapshot is accepted or rejected. Limiting the sum of range lengths would
reject previously accepted consent. Skipping section checks would allow a
malformed snapshot to replace authoritative cookies.

Keep the header, character, length, non-TCF section and cookie rules. For each
distinct TCF section, validate the last mapped value once, matching the
dependency's lookup semantics. Consume encoded fields without constructing
vendor sets. Preserve the lazy byte reads and final byte padding of
`iab_gpp` 0.1.2, EU v1 default consent, EU v2 restrictions, optional segment
types and uniqueness, and Canada's tolerated restriction errors and distinct
disclosed vendor format. Check EU v2 with `decode_tc_string` as well.
This depends on the bounded vendor decoder in #1875 for short valid strings.

The structural reader trades a small duplicate of the wire grammar for work
bounded by encoded size. Compare it with the pinned decoder on small cases
when updating the dependency. Header decoding and cookie policy are unchanged.
