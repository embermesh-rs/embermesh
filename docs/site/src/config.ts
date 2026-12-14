// Site settings shared by astro.config.ts, the content loader and the link plugin.

/**
 * Where links to files outside docs/ (../README.md, ../fw-nrf/...) point. Must end with "/".
 * Set to an empty string (DOCS_REPO_URL=) while the repository is private: such links are then
 * rendered as plain text, and the "Edit page" link is left out.
 */
export const REPO_URL: string =
  process.env.DOCS_REPO_URL ?? "https://github.com/embermesh-rs/embermesh/blob/dev/";

/** Same repository and branch, as the GitHub editor URL base. Empty when REPO_URL is empty. */
export const EDIT_URL: string = REPO_URL.replace("/blob/", "/edit/");

/** The public site, used for the canonical URLs and the sitemap. */
export const SITE_URL = "https://docs.embermesh.dev";

/** Directory of the Markdown sources, relative to the Astro project (docs/site). */
export const DOCS_DIR_FROM_PROJECT = "..";
