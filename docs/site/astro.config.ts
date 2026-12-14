import { defineConfig } from "astro/config";
import { unified } from "@astrojs/markdown-remark";
import starlight from "@astrojs/starlight";
import starlightLinksValidator from "starlight-links-validator";
import { SITE_URL } from "./src/config";
import { remarkDropFirstH1, remarkExposeSlug, remarkRewriteLinks } from "./src/plugins/docs-source";

export default defineConfig({
  site: SITE_URL,
  // Every page is a directory with an index.html, so Caddy's file_server needs no rewrite rules.
  trailingSlash: "always",
  build: { format: "directory", inlineStylesheets: "never" },
  // The remark/rehype pipeline (not Astro 7's default Satteri), so the link plugin is plain remark.
  markdown: {
    processor: unified({
      remarkPlugins: [remarkExposeSlug, remarkDropFirstH1, remarkRewriteLinks],
    }),
  },
  // Never inline bundled scripts as data: URLs or <script> bodies: keeps script-src simple.
  vite: { build: { assetsInlineLimit: 0 } },
  integrations: [
    starlight({
      title: "EmberMesh Docs",
      description: "Documentation for the EmberMesh firmware for MeshCore mesh radios.",
      logo: { src: "./public/embermesh-icon.svg", alt: "" },
      favicon: "/embermesh-icon.svg",
      social: [
        { icon: "github", label: "GitHub", href: "https://github.com/embermesh-rs/embermesh" },
      ],
      customCss: ["./src/styles/fonts.css", "./src/styles/theme.css"],
      components: { SocialIcons: "./src/components/SocialIcons.astro" },
      sidebar: [
        {
          label: "Get started",
          items: [
            { slug: "flashing", label: "Flashing" },
            { slug: "ota", label: "Over-the-air updates" },
            { slug: "migrating-from-zephcore", label: "Migrating from ZephCore" },
            { autogenerate: { directory: "guides" } },
          ],
        },
        {
          label: "Use",
          items: [
            { slug: "cli", label: "CLI reference" },
            { slug: "companion-wifi", label: "Companion over WiFi" },
            { slug: "observer", label: "Observer" },
            { slug: "bridges", label: "Bridges" },
          ],
        },
        {
          label: "Develop",
          items: [
            { slug: "building", label: "Building from source" },
            { slug: "rtt", label: "RTT logging" },
            { autogenerate: { directory: "develop" } },
          ],
        },
        {
          label: "Reference",
          items: [{ slug: "differences", label: "Differences from MeshCore" }],
        },
      ],
      plugins: [
        starlightLinksValidator({
          errorOnRelativeLinks: false,
          errorOnInvalidHashes: true,
          errorOnLocalLinks: true,
        }),
      ],
    }),
  ],
});
