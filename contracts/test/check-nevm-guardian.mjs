import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

const [, , manifests, wallet] = process.argv;
const { nevmGuardianDeployment, NEVM_GUARDIAN_PROFILE, NEVM_GUARDIAN_TIP } = await import(
  pathToFileURL(resolve(wallet, 'source/wallet/nevmGuardianDeployment.mjs'))
);
const read = (name) => JSON.parse(readFileSync(resolve(manifests, name)));
const zk = read('frame-bootstrap.json');
for (const chainId of [57, 5700]) {
  const manifest = read(`nevm-${chainId}.json`);
  assert.equal(manifest.chainId, chainId);
  assert.equal(manifest.accountProfile, NEVM_GUARDIAN_PROFILE);
  assert.equal(manifest.deploymentAuthorized, false);
  assert.equal(BigInt(manifest.maxManagementTipWeiPerGas), NEVM_GUARDIAN_TIP);
  assert.deepEqual(manifest.perAccount.guardianRecovery, zk.perAccount.guardianRecovery);
  const impl = manifest.sharedDeployments.frameAccountImplementation;
  assert.notEqual(impl.address, zk.sharedDeployments.frameAccountImplementation.address);
  const proxy = manifest.perAccount.frameAccount;
  assert.deepEqual(nevmGuardianDeployment, {
    implementation: impl.address,
    implementationHash: impl.runtimeHash,
    creationCode: proxy.initCodePrefix,
    creationCodeHash: proxy.initCodePrefixHash,
  });
}
