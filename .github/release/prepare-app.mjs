// Updates app version files during semantic-release's `prepare` lifecycle step:
// - Rust apps: `apps/<app>/Cargo.toml`, root `Cargo.lock`, and any `apps/<app>/skills/*/SKILL.md`
// - Docs/Node apps: `apps/<app>/package.json`
import { existsSync, globSync, readFileSync, writeFileSync } from 'node:fs';
import path from 'node:path';

/** Replaces `version = "..."` strictly inside the `[package]` table of Cargo.toml. */
export function updateCargoToml(tomlText, newVersion) {
  const match = /((?:^|\r?\n)\[package\]\s*\r?\n)([\s\S]*?)(?=\r?\n\[|$)/.exec(tomlText);
  if (!match) {
    throw new Error('Cargo.toml has no [package] section');
  }
  const [fullMatch, header, body] = match;
  if (!/^(\s*version\s*=\s*)"[^"]*"/m.test(body)) {
    throw new Error('Cargo.toml [package] section has no version field');
  }
  const updatedBody = body.replace(/^(\s*version\s*=\s*)"[^"]*"/m, `$1"${newVersion}"`);
  return tomlText.slice(0, match.index) + header + updatedBody + tomlText.slice(match.index + fullMatch.length);
}

/**
 * Updates the version of a workspace member inside Cargo.lock without touching external crates.
 * Workspace members have no `source = ...` field in their `[[package]]` stanza.
 */
export function updateCargoLock(lockText, appName, newVersion) {
  const escapedName = appName.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  const stanzaPattern = new RegExp(
    `(\\[\\[package\\]\\]\\r?\\nname = "${escapedName}"\\r?\\nversion = )"([^"]+)"([\\s\\S]*?)(?=\\r?\\n\\[\\[package\\]\\]|$)`,
    'g',
  );

  let updated = false;
  const result = lockText.replace(stanzaPattern, (match, prefix, _oldVersion, rest) => {
    if (/^\s*source\s*=/m.test(rest)) {
      return match;
    }
    updated = true;
    return `${prefix}"${newVersion}"${rest}`;
  });

  if (!updated) {
    throw new Error(`Cargo.lock has no workspace [[package]] entry for "${appName}"`);
  }
  return result;
}

/** Updates `library_version: '...'` inside a SKILL.md YAML frontmatter block. */
export function updateSkillFile(skillText, newVersion) {
  const match = /^(---\r?\n[\s\S]*?\r?\n---)/.exec(skillText);
  if (!match) return skillText;
  const frontmatter = match[1];
  const updatedFrontmatter = frontmatter.replace(
    /^(\s*library_version:\s*)(['"]?)[^'"\r\n]+\2/m,
    `$1'${newVersion}'`,
  );
  return updatedFrontmatter + skillText.slice(frontmatter.length);
}

/** Updates the top-level `"version"` field of a package.json file while preserving indentation. */
export function updatePackageJson(jsonText, newVersion) {
  if (!/^(\s*"version"\s*:\s*)"[^"]*"/m.test(jsonText)) {
    throw new Error('package.json has no version field');
  }
  return jsonText.replace(/^(\s*"version"\s*:\s*)"[^"]*"/m, `$1"${newVersion}"`);
}

/** Lists repo-relative SKILL.md paths under an app directory. */
export function findSkillFiles(rootDir, appDir) {
  const fullAppDir = path.join(rootDir, appDir);
  return globSync('skills/*/SKILL.md', { cwd: fullAppDir })
    .sort((a, b) => a.localeCompare(b))
    .map((rel) => path.posix.join(appDir.replace(/\\/g, '/'), rel.replace(/\\/g, '/')));
}

/** Applies all version updates on disk for `app` and returns the modified repo-relative paths. */
export function prepareAppVersion(rootDir, app, newVersion) {
  const modified = [];

  if (app.kind === 'rust') {
    const cargoRel = path.posix.join(app.dir, 'Cargo.toml');
    const cargoAbs = path.join(rootDir, cargoRel);
    writeFileSync(cargoAbs, updateCargoToml(readFileSync(cargoAbs, 'utf8'), newVersion), 'utf8');
    modified.push(cargoRel);

    const lockAbs = path.join(rootDir, 'Cargo.lock');
    if (existsSync(lockAbs)) {
      writeFileSync(lockAbs, updateCargoLock(readFileSync(lockAbs, 'utf8'), app.name, newVersion), 'utf8');
      modified.push('Cargo.lock');
    }

    for (const skillRel of findSkillFiles(rootDir, app.dir)) {
      const skillAbs = path.join(rootDir, skillRel);
      const original = readFileSync(skillAbs, 'utf8');
      const next = updateSkillFile(original, newVersion);
      if (next !== original) {
        writeFileSync(skillAbs, next, 'utf8');
        modified.push(skillRel);
      }
    }
    return modified;
  }

  const pkgRel = path.posix.join(app.dir, 'package.json');
  const pkgAbs = path.join(rootDir, pkgRel);
  writeFileSync(pkgAbs, updatePackageJson(readFileSync(pkgAbs, 'utf8'), newVersion), 'utf8');
  modified.push(pkgRel);
  return modified;
}
