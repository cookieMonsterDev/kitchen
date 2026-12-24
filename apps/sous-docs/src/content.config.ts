import { defineCollection } from 'astro:content';
import { glob } from 'astro/loaders';
import { z } from 'astro/zod';

// Folders become URL segments: sous-files/guides/storage.md → /docs/sous-files/guides/storage/
const docs = defineCollection({
  loader: glob({ pattern: '**/*.md', base: './src/content/docs' }),
  schema: z.object({
    title: z.string(),
    description: z.string(),
    /** Position within the section. */
    order: z.number(),
  }),
});

export const collections = { docs };
