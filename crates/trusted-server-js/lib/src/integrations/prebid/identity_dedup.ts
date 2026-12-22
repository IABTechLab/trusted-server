type Fields = Record<string, unknown>;

function fields(value: unknown): Fields {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
    ? (value as Fields)
    : {};
}

function ordered(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(ordered);
  if (value !== null && typeof value === 'object') {
    return Object.fromEntries(
      Object.keys(value)
        .sort()
        .map((key) => [key, ordered((value as Fields)[key])])
    );
  }
  return value;
}

function deduplicateEids(value: unknown): unknown {
  if (!Array.isArray(value)) return value;
  const seen = new Set<string>();
  let changed = false;
  const result = value.flatMap((rawEid) => {
    const eid = fields(rawEid);
    if (typeof eid.source !== 'string' || !Array.isArray(eid.uids)) return [rawEid];
    const { uids: originalUids, ...metadata } = eid;
    const uids = originalUids.filter((rawUid) => {
      const uid = fields(rawUid);
      if (typeof uid.id !== 'string') return true;
      const key = JSON.stringify(ordered([metadata, uid]));
      if (seen.has(key)) return false;
      seen.add(key);
      return true;
    });
    if (uids.length === originalUids.length) return [rawEid];
    changed = true;
    return uids.length ? [{ ...eid, uids }] : [];
  });
  return changed ? result : value;
}

/** Remove exact repeated UID data from an outgoing Prebid OpenRTB copy. */
function deduplicateOrtb2(ortb2: unknown): boolean {
  const user = fields(fields(ortb2).user);
  let changed = false;
  for (const container of [user, fields(user.ext)]) {
    const eids = deduplicateEids(container.eids);
    if (eids !== container.eids) {
      container.eids = eids;
      changed = true;
    }
  }
  return changed;
}

/** Normalize the client bidder copy after native User ID enrichment and activity filtering. */
export function deduplicateBidderEids(request: unknown): void {
  try {
    deduplicateOrtb2(fields(request).ortb2);
  } catch {
    // Publisher listeners can replace or freeze event data. Leave it usable.
  }
}

/** Normalize the final PBS body before Prebid sends or compresses it. */
export function deduplicatePbsEids(request: unknown): void {
  try {
    const data = fields(request);
    if (typeof data.requestJson !== 'string') return;
    const payload: unknown = JSON.parse(data.requestJson);
    let changed = deduplicateOrtb2(payload);
    const bidderConfig = fields(fields(fields(payload).ext).prebid).bidderconfig;
    if (Array.isArray(bidderConfig)) {
      for (const entry of bidderConfig) {
        changed = deduplicateOrtb2(fields(fields(entry).config).ortb2) || changed;
      }
    }
    if (changed) data.requestJson = JSON.stringify(payload);
  } catch {
    // Preserve Prebid's existing handling of malformed or unavailable payloads.
  }
}
