/** HTML inputs shared by the localization validity and reachability gates. */

import fs from 'node:fs/promises';
import path from 'node:path';

export const i18nDataAttributes = /data-i18n(?:-html|-placeholder|-title|-aria-label)?\s*=\s*["']([^"']+)["']/g;

async function* authoredHtml(directory) {
  let entries;
  try {
    entries = await fs.readdir(directory, { withFileTypes: true });
  } catch (error) {
    if (error?.code === 'ENOENT') return;
    throw error;
  }
  for (const entry of entries) {
    const file = path.join(directory, entry.name);
    if (entry.isDirectory()) yield* authoredHtml(file);
    else if (entry.isFile() && entry.name.endsWith('.html')) yield file;
  }
}

export async function frontendI18nHtmlFiles(repositoryRoot) {
  const files = [path.join(repositoryRoot, 'index.html'), path.join(repositoryRoot, 'static/admin.html')];
  for (const directory of ['frontend/src', 'static/settings_panels']) {
    for await (const file of authoredHtml(path.join(repositoryRoot, directory))) files.push(file);
  }
  return files.sort();
}
