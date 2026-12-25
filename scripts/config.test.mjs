import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { validateConfig, releaseConfig } from './config.mjs';
const base = JSON.parse(readFileSync(new URL('../src-tauri/tauri.conf.json', import.meta.url)));
const staging = JSON.parse(readFileSync(new URL('../src-tauri/tauri.staging.conf.json', import.meta.url)));
test('production and staging are separately bound to the intended origin', () => {
  validateConfig(base);
  validateConfig({ ...base, ...staging, app: { ...base.app, security: { ...base.app.security, ...staging.app.security } }, plugins: { ...base.plugins, ...staging.plugins } }, 'staging');
});
test('red proof: configuration checker rejects staging in production and exposed native APIs', () => {
  const wrongOrigin = structuredClone(base); wrongOrigin.plugins.desktop.origin = 'https://dev-access.cognuum.com';
  assert.throws(() => validateConfig(wrongOrigin));
  const bridge = structuredClone(base); bridge.app.security.capabilities = ['remote-filesystem'];
  assert.throws(() => validateConfig(bridge));
  const crossOrigin = structuredClone(base); crossOrigin.app.security.capabilities[0].remote.urls.push('https://evil.test/*');
  assert.throws(() => validateConfig(crossOrigin));
  const filesystem = structuredClone(base); filesystem.app.security.capabilities[0].permissions.push('fs:default');
  assert.throws(() => validateConfig(filesystem));
  const global = structuredClone(base); global.app.withGlobalTauri = true;
  assert.throws(() => validateConfig(global));
});
test('signed releases fail closed without signing credentials', () => {
  assert.throws(() => releaseConfig('production', 'darwin', {}), /Missing release configuration/);
  const env = { TAURI_UPDATER_PUBLIC_KEY: 'dGVzdA==', TAURI_SIGNING_PRIVATE_KEY: 'fixture', WINDOWS_SIGN_COMMAND: 'sign-test %1' };
  assert.match(releaseConfig('production', 'win32', env).plugins.updater.endpoints[0], /cognuum-dektop\/releases\/latest\/download/);
  assert.match(releaseConfig('staging', 'win32', env).plugins.updater.endpoints[0], /releases\/download\/staging/);
  assert.throws(() => releaseConfig('production', 'win32', { ...env, WINDOWS_SIGN_COMMAND: '' }));
});

// ── Device unlock: the macOS keychain entitlement travels only with a profile ──
import { releaseFiles, restrictedEntitlements, RELEASE_ENTITLEMENTS, RESTRICTED_ENTITLEMENTS, PROVISIONING_PROFILE } from './config.mjs';
const macEnv = {
  TAURI_UPDATER_PUBLIC_KEY: 'dGVzdA==', TAURI_SIGNING_PRIVATE_KEY: 'fixture', APPLE_CERTIFICATE: 'fixture',
  APPLE_CERTIFICATE_PASSWORD: 'fixture', APPLE_SIGNING_IDENTITY: 'Developer ID Application: Fixture', APPLE_ID: 'fixture',
  APPLE_PASSWORD: 'fixture', APPLE_TEAM_ID: 'ABCDE12345',
};
const profile = Buffer.alloc(2048, 7).toString('base64');

test('a signed Mac release without a provisioning profile ships without device unlock, exactly as before', () => {
  const config = releaseConfig('production', 'darwin', macEnv);
  assert.equal(config.bundle.macOS, undefined);
  assert.deepEqual(releaseFiles('production', 'darwin', macEnv), []);
});

test('a provisioning profile adds the keychain entitlement for that channel and embeds the profile', () => {
  for (const [channel, identifier] of [['production', 'com.cognuum.desktop'], ['staging', 'com.cognuum.desktop.staging']]) {
    const env = { ...macEnv, APPLE_PROVISIONING_PROFILE: profile };
    const config = releaseConfig(channel, 'darwin', env);
    assert.deepEqual(config.bundle.macOS, { entitlements: RELEASE_ENTITLEMENTS, files: { [PROVISIONING_PROFILE]: PROVISIONING_PROFILE } });
    const [entitlements, embedded] = releaseFiles(channel, 'darwin', env);
    assert.equal(entitlements.path, `src-tauri/${RELEASE_ENTITLEMENTS}`);
    assert.equal(embedded.path, `src-tauri/${PROVISIONING_PROFILE}`);
    assert.deepEqual(embedded.content, Buffer.alloc(2048, 7));
    assert.deepEqual(restrictedEntitlements(entitlements.content), ['com.apple.application-identifier', 'com.apple.developer.team-identifier', 'keychain-access-groups']);
    assert.match(entitlements.content, new RegExp(`<key>com.apple.application-identifier</key><string>ABCDE12345\\.${identifier.replaceAll('.', '\\.')}</string>`));
    assert.match(entitlements.content, new RegExp(`<key>keychain-access-groups</key><array><string>ABCDE12345\\.${identifier.replaceAll('.', '\\.')}</string></array>`));
    // Everything the base file grants survives the swap: take the three added
    // lines away and the base file is what is left, byte for byte.
    const base = readFileSync(new URL('../src-tauri/Entitlements.plist', import.meta.url), 'utf8');
    const added = line => RESTRICTED_ENTITLEMENTS.some(key => line.includes(`<key>${key}</key>`));
    assert.equal(entitlements.content.split('\n').filter(line => !added(line)).join('\n'), base);
    assert.equal(entitlements.content.split('\n').filter(added).length, 3);
    assert.match(entitlements.content, /<key>com\.apple\.security\.device\.audio-input<\/key><true\/>/);
  }
});

test('red proof: a malformed team or profile stops the release instead of producing a build that cannot launch', () => {
  const env = { ...macEnv, APPLE_PROVISIONING_PROFILE: profile };
  for (const team of ['', 'abcde12345', 'ABCDE1234', 'ABCDE12345.evil', '../ABCDE1234']) {
    assert.throws(() => releaseConfig('production', 'darwin', { ...env, APPLE_TEAM_ID: team }));
    assert.throws(() => releaseFiles('production', 'darwin', { ...env, APPLE_TEAM_ID: team }));
  }
  for (const bad of ['not base64!', Buffer.alloc(16, 1).toString('base64')]) {
    assert.throws(() => releaseConfig('production', 'darwin', { ...env, APPLE_PROVISIONING_PROFILE: bad }), /Invalid provisioning profile/);
  }
  // Windows never receives macOS signing material, whatever the environment holds.
  const windows = { ...env, WINDOWS_SIGN_COMMAND: 'sign-test %1' };
  assert.equal(releaseConfig('production', 'win32', windows).bundle.macOS, undefined);
  assert.deepEqual(releaseFiles('production', 'win32', windows), []);
});

test('the entitlements every unsigned and development build uses carry nothing restricted', () => {
  const base = readFileSync(new URL('../src-tauri/Entitlements.plist', import.meta.url), 'utf8');
  assert.deepEqual(restrictedEntitlements(base), []);
  // Red proof: the same predicate does see a restricted key when one is present.
  assert.deepEqual(restrictedEntitlements(base.replace('</dict>', '<key>keychain-access-groups</key><array/></dict>')), ['keychain-access-groups']);
});
