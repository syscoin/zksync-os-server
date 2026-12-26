// Recreate the registered batch-six withdrawal without reading its signed bytes
// or using an RPC. The replay host independently checks execution and the message.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

const [, , wallet, registered] = process.argv;
const load = name => import(pathToFileURL(resolve(wallet, name)));
const { AbiCoder, Interface, ZeroAddress, ZeroHash, concat, getBytes, keccak256 } =
  createRequire(resolve(wallet, 'package.json'))('ethers');
const { guardianDeployment: profile } = await load('source/wallet/guardianDeployment.mjs');
const { prepareNativeAccountAction } = await load('source/wallet/eip8141NativeAccount.mjs');
const { createFixtureSigner } = await load('scripts/shrincs-dev/development-signer.mjs');
const wasm = await WebAssembly.compile(
  readFileSync(resolve(wallet, 'scripts/shrincs-dev/private-signer.wasm')),
);

// Public, stateless fixture keys only. Never fund these addresses on a live chain.
async function ownerFor(tag) {
  const signer = await createFixtureSigner(wasm, Buffer.alloc(48, tag), false, 'zksys');
  return { signer, opening: { publicKey: signer.publicKey, salt: Buffer.alloc(32, tag + 0x10) } };
}
const { signer, opening: owner } = await ownerFor(0x24);
const { opening: nextOwner } = await ownerFor(0xc4);

const coder = AbiCoder.defaultAbiCoder();
const interop = new Interface([
  'function sendBundle(bytes,(bytes,bytes,bytes[])[],bytes[]) payable',
  'function indirectCall(uint256)',
  'function interopCallValue(uint256)',
  'function interopBundleSalt(bytes32)',
]);
const value = 10n ** 18n;
const recipient = '0x' + '47'.repeat(20);
const target = '0x000000000000000000000000000000000001000d';
const asset = keccak256(coder.encode(['uint256', 'address', 'address'], [
  57n, '0x0000000000000000000000000000000000010004', '0x0000000000000000000000000000000000000001',
]));
const burn = coder.encode(['uint256', 'address', 'address'], [value, recipient, ZeroAddress]);
// The live bridge chooses this salt randomly. Reuse the recorded value for byte equality.
const salt = '0x8827b9e2f97d047bac65dd3645d76d6d53c19c2e4f49563f7a04da9e4b85bfbe';
const data = interop.encodeFunctionData('sendBundle', [
  '0x00010000013900', // ERC-7930 chain 57
  [[
    '0x0001000000140000000000000000000000000000000000010003',
    concat(['0x01', coder.encode(['bytes32', 'bytes'], [asset, burn])]),
    [interop.encodeFunctionData('indirectCall', [value]), interop.encodeFunctionData('interopCallValue', [0n])],
  ]],
  [interop.encodeFunctionData('interopBundleSalt', [salt])],
]);

const state = {
  nonce: 0n, rotation: 0n, commitment: null, deployed: false,
  tankCredit: 0n, balance: 2_000_807_000_000_000_000n,
};
const plan = prepareNativeAccountAction({
  profile, userSalt: ZeroHash, initialOwner: owner, owner, nextOwner, state,
  // Let the wallet select its own stateless proof budget.
  limits: {
    deploy: { execution: 120_000n, state: 500_000n },
    verify: { execution: 150_000n, state: 500_000n },
    rotate: { execution: 128_000n, state: 200_000n },
    send: { execution: 2_000_000n, state: 8_000_000n },
  },
  fees: { maxFee: 23_608_230_000n, tip: 0n },
  signatureBytes: 5777,
  action: { kind: 'execute', target, data, value },
}, 5757n);
const signed = await plan.authorize({
  approve: review => review.sender === '0xF93E378eEf420171957Ef7b73cB38D7ACa09c25B' &&
    review.action.target.toLowerCase() === target && review.action.data === data &&
    review.action.value === value && review.tip === 0n,
  observe: () => state,
  sign: (digest, size) => signer.signPrepared(actual => {
    assert.equal(actual, size);
    return getBytes(digest);
  }),
  verify: (digest, proof) => signer.verifyProof(getBytes(digest), getBytes(proof)),
});
assert.equal(signed.raw + '\n', readFileSync(resolve(registered, 'withdrawal.hex'), 'utf8'),
  'The pinned Pali withdrawal differs from the registered batch-six transaction');
console.log('Registered 5757 withdrawal matches Pali:', signed.id);
