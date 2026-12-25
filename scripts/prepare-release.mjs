import { writeFileSync } from 'node:fs';
import { releaseConfig, releaseFiles } from './config.mjs';
const channel = process.argv[2];
try {
  const config = releaseConfig(channel, process.platform, process.env);
  // Written only for a macOS release that was given a provisioning profile;
  // both paths are gitignored and exist for this build alone.
  for (const file of releaseFiles(channel, process.platform, process.env)) writeFileSync(file.path, file.content);
  writeFileSync('release-config.json', JSON.stringify(config, null, 2));
} catch (error) { console.error(error.message); process.exitCode = 1; }
