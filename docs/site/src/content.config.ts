import { defineCollection } from "astro:content";
import { docsSchema } from "@astrojs/starlight/schema";
import { docsSourceLoader } from "./plugins/docs-source";

export const collections = {
  docs: defineCollection({ loader: docsSourceLoader(), schema: docsSchema() }),
};
