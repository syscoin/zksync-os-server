import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

const [, , manifests, wallet] = process.argv;
const load = name => import(pathToFileURL(resolve(wallet, 'source/wallet', name)));
const { guardianDeployment } = await load('guardianDeployment.mjs');
const { NEVM_GUARDIAN_PROFILE } = await load('nevmGuardianDeployment.mjs');
const { loadNevmProfile } = await load('nevmFrameProfile.mjs');
const { prepareNativeAccountDeployment } = await load('eip8141NativeAccount.mjs');
const { concat, getCreate2Address, keccak256, sha256, toBeHex, toQuantity, toUtf8Bytes } =
  createRequire(resolve(wallet, 'package.json'))('ethers');
const read = name => JSON.parse(readFileSync(resolve(manifests, name)));
const shared = read('frame-bootstrap.json');

// Exercise Pali's chain and profile selection offline. Do not pass any
// implementation addresses or creation code from the manifest to the loader.
async function nevmProfile({ chainId, accountProfile }, genesisHash) {
  const network = toQuantity(chainId);
  const blockHash = '0x' + '42'.repeat(32);
  const request = async (method, params) => {
    if (method === 'eth_chainId') return network;
    if (method === 'eth_getFrameStatus') return {
      chainId: network, genesisHash, blockHash, blockNumber: '0x1', active: true,
      type: '0x6', frameProfile: 'eip8141', frameFeeAsset: { kind: 'nativeSys' },
    };
    assert.equal(method, 'eth_getBlockByNumber');
    if (params[0] === '0x0') return { number: '0x0', hash: genesisHash };
    assert.equal(params[0], '0x1');
    return { number: '0x1', hash: blockHash, baseFeePerGas: '0x1' };
  };
  return loadNevmProfile(request, { enabled: true, chainId, genesisHash, accountProfile });
}

// A single synthetic opening isolates the effect of chain and implementation.
// Compute the commitment and address from the manifest independently of Pali.
const owner = { publicKey: '0x' + '01'.repeat(48), salt: '0x' + '01'.repeat(32) };
const salt = '0x' + '09'.repeat(32);
const tag = sha256(toUtf8Bytes('Syscoin/Frame/SHRINCS/AccountKey/v1'));
const proxies = new Set();
function check(manifest, profile) {
  const chain = BigInt(manifest.chainId);
  const impl = manifest.sharedDeployments.frameAccountImplementation;
  const proxy = manifest.perAccount.frameAccount;
  const factory = manifest.prerequisites.create2Factory.address;
  assert.equal(manifest.deploymentAuthorized, false);
  assert.equal(profile.chainId, chain);
  assert.equal(profile.implementation.toLowerCase(), impl.address);
  assert.equal(profile.implementationHash, impl.runtimeHash);
  assert.equal(profile.creationCode, proxy.initCodePrefix);
  assert.equal(profile.creationCodeHash, proxy.initCodePrefixHash);
  assert.equal(keccak256(impl.initCode), impl.initCodeHash);
  assert.equal(getCreate2Address(factory, impl.salt, impl.initCodeHash).toLowerCase(), impl.address);
  const commitment = sha256(concat([
    tag, tag, toBeHex(chain, 32), toBeHex(0, 8), owner.salt, sha256(owner.publicKey),
  ]));
  const hash = keccak256(concat([proxy.initCodePrefix, commitment]));
  const predicted = prepareNativeAccountDeployment(profile, salt, owner, chain);
  assert.equal(predicted.initialOwner, commitment);
  assert.equal(predicted.initCodeHash, hash);
  assert.equal(predicted.sender, getCreate2Address(factory, salt, hash));
  proxies.add(predicted.sender);
  console.log(manifest.chainId, manifest.schema, 'synthetic proxy', predicted.sender);
}

assert.equal(shared.chainId, 5757);
assert.equal(shared.settlementChainId, 57);
assert.equal(shared.schema, 'zksys-v33-frame-bootstrap-review-v1');
check(shared, guardianDeployment);
for (const [chainId, genesis] of [
  [57, '0x2112327cad6deec6ada8bd7e5d33d263b57742a8495f3b641faa326b55b1c666'],
  [5700, '0x5fb22cd4425cea75d2ddaf5fbafb247bb682f407575c599d954b811214c3617c'],
]) {
  const ordinary = read(`nevm-ordinary-${chainId}.json`);
  const guardian = read(`nevm-${chainId}.json`);
  assert.equal(ordinary.schema, 'nevm-ordinary-review-v1');
  assert.equal(ordinary.accountProfile, undefined);
  assert.equal(ordinary.maxManagementTipWeiPerGas, 0);
  assert.deepEqual(ordinary.sharedDeployments, shared.sharedDeployments);
  assert.deepEqual(ordinary.perAccount, shared.perAccount);
  assert.equal(guardian.schema, 'nevm-guardian-review-v1');
  assert.equal(guardian.accountProfile, NEVM_GUARDIAN_PROFILE);
  for (const manifest of [ordinary, guardian]) {
    assert.equal(manifest.chainId, chainId);
    assert.equal(manifest.settlementChainId, undefined);
    check(manifest, await nevmProfile(manifest, genesis));
  }
}
assert.equal(proxies.size, 5);
