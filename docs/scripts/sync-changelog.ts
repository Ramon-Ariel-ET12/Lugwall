import { readFile, writeFile } from 'node:fs/promises';
import { fileURLToPath } from 'node:url';

// CHANGELOG.md at the repository root is the single source of truth. Starlight
// needs a real content file with frontmatter, so this script writes a generated
// page before every dev/build run. The page is gitignored.
const source = fileURLToPath(new URL('../../CHANGELOG.md', import.meta.url));
const target = fileURLToPath(new URL('../src/content/docs/changelog.md', import.meta.url));
const repo = process.env.GITHUB_REPOSITORY || 'Ramon-Ariel-ET12/Wallflux';

const raw = await readFile(source, 'utf8');
const body = raw.replace(/^# Changelog\s*\n+/, '');

const frontmatter = `---
title: Changelog
description: Release history for Wallflux, newest first.
tableOfContents:
  minHeadingLevel: 2
  maxHeadingLevel: 2
editUrl: https://github.com/${repo}/edit/master/CHANGELOG.md
---

`;

await writeFile(target, frontmatter + body);
