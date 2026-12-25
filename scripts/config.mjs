import { readFileSync } from 'node:fs';
export const REPOSITORY = 'TMK-Intelligence/cognuum-dektop';
export function validateConfig(config, channel = 'production') {
  const expected = channel === 'production'
    ? ['https://access.cognuum.com', 'cognuum', 'com.cognuum.desktop']
    : ['https://staging-access.cognuum.com', 'cognuum-staging', 'com.cognuum.desktop.staging'];
  if (!['production', 'staging'].includes(channel)) throw new Error('Unknown channel');
  const desktop = config.plugins?.desktop;
  if (desktop?.origin !== expected[0] || desktop?.channel !== channel || desktop?.scheme !== expected[1] || config.identifier !== expected[2]) throw new Error('Desktop environment mismatch');
  if (config.app.withGlobalTauri !== false) throw new Error('Global native APIs must remain disabled');
  const expectedCapability = {
    identifier: 'desktop-workspace', local: false, windows: ['main', 'workspace-*'], platforms: ['macOS', 'windows'],
    remote: { urls: [`${expected[0]}/*`] },
    permissions: ['allow-desktop-auth-read', 'allow-desktop-auth-write', 'allow-desktop-auth-lock', 'allow-desktop-auth-unlock', 'allow-desktop-workspace-ready', 'allow-desktop-save-pdf', 'allow-desktop-voice-start', 'allow-desktop-voice-control', 'allow-desktop-unlock-status', 'allow-desktop-unlock-enable', 'allow-desktop-unlock-disable', 'allow-desktop-unlock', 'core:event:allow-listen', 'core:event:allow-unlisten'],
  };
  if (JSON.stringify(config.app.security.capabilities) !== JSON.stringify([expectedCapability])) throw new Error('Only the channel-bound workspace bridge is permitted');
  if (config.app.windows.length !== 0) throw new Error('Windows must use the guarded native builder');
  if (config.plugins['deep-link'].desktop.schemes.join(',') !== expected[1]) throw new Error('Deep-link channel mismatch');
}

const IDENTIFIERS = { production: 'com.cognuum.desktop', staging: 'com.cognuum.desktop.staging' };
export const RELEASE_ENTITLEMENTS = 'Entitlements.release.plist';
export const PROVISIONING_PROFILE = 'embedded.provisionprofile';
/** Entitlements that are only valid in a Developer ID build carrying a matching
 * provisioning profile. They must never reach Entitlements.plist: an ad-hoc
 * signed preview or development build that claims them is stopped at launch. */
export const RESTRICTED_ENTITLEMENTS = ['com.apple.application-identifier', 'com.apple.developer.team-identifier', 'keychain-access-groups'];
export function restrictedEntitlements(plist) {
  return RESTRICTED_ENTITLEMENTS.filter(key => plist.includes(`<key>${key}</key>`));
}

/** Device unlock on macOS keeps its key in the data-protection keychain, which
 * admits only an application identifier authorised by a provisioning profile.
 * The profile is optional: without it the signed build simply reports device
 * unlock as unavailable. With it, the team and profile must be well-formed. */
function macUnlock(channel, env) {
  const profile = env.APPLE_PROVISIONING_PROFILE?.trim();
  if (!profile) return null;
  if (!/^[A-Z0-9]{10}$/.test(env.APPLE_TEAM_ID ?? '')) throw new Error('Invalid Apple team identifier');
  const bytes = Buffer.from(profile, 'base64');
  if (!/^[A-Za-z0-9+/]+={0,2}$/.test(profile) || bytes.length < 1024) throw new Error('Invalid provisioning profile');
  const application = `${env.APPLE_TEAM_ID}.${IDENTIFIERS[channel]}`;
  // Everything the base file grants, plus the three restricted keys: an
  // entitlement added to Entitlements.plist later reaches this build too.
  const base = readFileSync(new URL('../src-tauri/Entitlements.plist', import.meta.url), 'utf8');
  const end = '</dict></plist>';
  if (base.split(end).length !== 2 || restrictedEntitlements(base).length) throw new Error('Unexpected base entitlements');
  const entitlements = base.replace(end, `  <key>com.apple.application-identifier</key><string>${application}</string>
  <key>com.apple.developer.team-identifier</key><string>${env.APPLE_TEAM_ID}</string>
  <key>keychain-access-groups</key><array><string>${application}</string></array>
${end}`);
  return [
    { path: `src-tauri/${RELEASE_ENTITLEMENTS}`, content: entitlements },
    { path: `src-tauri/${PROVISIONING_PROFILE}`, content: bytes },
  ];
}

/** Files a signed release needs beside its configuration. Empty unless this is
 * a macOS release with a provisioning profile. */
export function releaseFiles(channel, platform, env) {
  if (!['production', 'staging'].includes(channel)) throw new Error('Unknown channel');
  return platform === 'darwin' ? macUnlock(channel, env) ?? [] : [];
}

export function releaseConfig(channel, platform, env) {
  if (!['production', 'staging'].includes(channel)) throw new Error('Unknown channel');
  const names = ['TAURI_UPDATER_PUBLIC_KEY', 'TAURI_SIGNING_PRIVATE_KEY'];
  if (platform === 'darwin') names.push('APPLE_CERTIFICATE', 'APPLE_CERTIFICATE_PASSWORD', 'APPLE_SIGNING_IDENTITY', 'APPLE_ID', 'APPLE_PASSWORD', 'APPLE_TEAM_ID');
  else if (platform === 'win32') names.push('WINDOWS_SIGN_COMMAND');
  else throw new Error('Only macOS and Windows are supported');
  const missing = names.filter(name => !env[name]?.trim());
  if (missing.length) throw new Error(`Missing release configuration: ${missing.join(', ')}`);
  if (!/^[A-Za-z0-9+/=]+$/.test(env.TAURI_UPDATER_PUBLIC_KEY)) throw new Error('Invalid updater public key');
  const endpoint = channel === 'production'
    ? `https://github.com/${REPOSITORY}/releases/latest/download/latest.json`
    : `https://github.com/${REPOSITORY}/releases/download/staging/latest.json`;
  const macOS = platform === 'darwin' && macUnlock(channel, env)
    ? { macOS: { entitlements: RELEASE_ENTITLEMENTS, files: { [PROVISIONING_PROFILE]: PROVISIONING_PROFILE } } } : {};
  return {
    bundle: { createUpdaterArtifacts: true, ...(platform === 'win32' ? { windows: { signCommand: env.WINDOWS_SIGN_COMMAND } } : {}), ...macOS },
    plugins: { updater: { pubkey: env.TAURI_UPDATER_PUBLIC_KEY, endpoints: [endpoint] } },
  };
}
