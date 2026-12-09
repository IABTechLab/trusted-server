import fixture from './sdk-url-ownership.json';

/** One row of the shared SDK URL ownership corpus, which the Rust tests also read. */
export interface UrlCase {
  /** Descriptive case name for test titles. */
  name: string;
  /** Input before browser DOM URL resolution. */
  url: string;
  /** Expected integration ID, or `null` for an unowned URL. */
  owner: string | null;
  /** Owner after DOM insertion, when that differs from `owner`. */
  insertionOwner?: string;
  /** First-party route and query both GPT rewriters produce for a bootstrap URL. */
  bootstrapRoute?: string;
}

/** Every row of `sdk-url-ownership.json`. */
export const sdkUrlCases: UrlCase[] = fixture;
