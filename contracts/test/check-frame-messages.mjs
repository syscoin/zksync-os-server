import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { readFileSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const [, , manifests, wallet, exportPath] = process.argv;
const dev = resolve(wallet, 'scripts/shrincs-dev');
const { createFixtureSigner } = await import(pathToFileURL(resolve(dev, 'development-signer.mjs')));
const { ownerCommitment } = await import(pathToFileURL(resolve(dev, 'payment-frame.mjs')));
const { AbiCoder, TypedDataEncoder, concat, getBytes, hashMessage, id, keccak256, sha256 } =
  createRequire(resolve(wallet, 'package.json'))('ethers');
const verifier = fileURLToPath(new URL('eels/verify-shrincs.mjs', import.meta.url));
const wasm = resolve(dev, 'private-signer.wasm');
const module = await WebAssembly.compile(readFileSync(wasm));
const coder = AbiCoder.defaultAbiCoder();
const proxy = '0x5555555555555555555555555555555555555555';
const rotation = 7n;
const vectors = [];

for (const chain of [5757, 57, 5700]) {
  const name = chain === 5757 ? 'frame-bootstrap.json' : `nevm-${chain}.json`;
  const manifest = JSON.parse(readFileSync(resolve(manifests, name)));
  assert.equal(manifest.chainId, chain);
  const key = (role) => createFixtureSigner(module,
    createHash('sha384').update(`offline-erc1271/${chain}/${role}`).digest(), false, 'zksys');
  const payment = await key('payment');
  const alice = await key('alice');
  const bob = await key('bob');
  const inner = (digest, domain = chain, account = proxy) => keccak256(coder.encode(
    ['bytes32', 'uint256', 'address', 'uint64', 'bytes32'],
    [id('Syscoin/Frame/SHRINCS/Message/v1'), domain, account, rotation, digest],
  ));
  const personal = hashMessage('Frame account conformance');
  const typed = TypedDataEncoder.hash(
    { name: 'Frame fixture', version: '1', chainId: chain },
    { Login: [{ name: 'account', type: 'address' }] }, { account: proxy },
  );
  const personalSignature = alice.sign(getBytes(inner(personal)));
  const typedSignature = bob.sign(getBytes(inner(typed)));
  const cases = [];
  function check(label, signer, digest, signature, valid) {
    // Open the correct commitment even for a mismatched signature. A policy
    // rejection before the verifier would not exercise the same reference input.
    const publicKey = signer.publicKey;
    const root = ownerCommitment(BigInt(chain), rotation, sha256(publicKey), payment.publicKey);
    const envelope = concat([sha256(payment.publicKey), publicKey, signature]);
    const input = concat([sha256(publicKey), inner(digest), publicKey, signature]).slice(2);
    const result = execFileSync(process.execPath, [verifier, wasm], { input, encoding: 'utf8' });
    assert.equal(result, valid ? 'valid' : 'invalid', `${chain}: ${label}`);
    cases.push([label, root, digest, envelope, valid]);
    vectors.push({ chain, label, input, valid });
  }
  check('personal message', alice, personal, personalSignature, true);
  check('typed data', bob, typed, typedSignature, true);
  check('different digest', alice, typed, personalSignature, false);
  check('different signer', bob, personal, personalSignature, false);
  check('different chain', alice, personal,
    alice.sign(getBytes(inner(personal, chain === 57 ? 5757 : 57))), false);
  check('different proxy', bob, typed,
    bob.sign(getBytes(inner(typed, chain, '0x6666666666666666666666666666666666666666'))), false);
  const changed = Buffer.from(typedSignature);
  changed[changed.length - 1] ^= 1;
  check('changed signature', bob, typed, changed, false);

  console.log(`ERC-1271 chain ${chain}: ${cases.length} reference vectors`);
  const implementation = manifest.sharedDeployments.frameAccountImplementation;
  // The per-account template ends with the ABI-encoded implementation and
  // runtime hash. RecoveryFixture supplies these words for its own deployment.
  const template = manifest.perAccount.frameAccount.initCodePrefix;
  const args = coder.encode(['address', 'bytes32'], [implementation.address, implementation.runtimeHash]);
  assert.ok(template.endsWith(args.slice(2)));
  const report = execFileSync('forge', [
    // The receiver test records executed opcodes even in JSON mode.
    'test', '-vvv', '--json', '--root', '.', '--contracts', 'src', '--use', process.env.SOLC || 'solc',
    '--evm-version', 'cancun', '--chain-id', String(chain),
    '--match-contract', '^PaliFrame(MessageParityTest|RecoveryTestFreshness|ReceiverTest)$',
  ], {
    cwd: new URL('../', import.meta.url),
    // Forge includes execution traces in the JSON for passing tests too.
    maxBuffer: 16 * 1024 * 1024,
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'inherit'],
    env: {
      ...process.env,
      FRAME_IMPLEMENTATION_INIT: implementation.initCode,
      FRAME_PROXY_INIT: template.slice(0, -(args.length - 2)),
      FRAME_MESSAGE_CHAIN: String(chain),
      FRAME_MESSAGE_VECTOR: coder.encode(['bytes32', 'bytes32', 'bytes'], cases[0].slice(1, 4)),
      FRAME_MESSAGE_CASES: coder.encode(['tuple(string,bytes32,bytes32,bytes,bool)[]'], [cases]),
    },
  });
  // Forge can exit successfully when a filter matches no tests.
  const suites = Object.values(JSON.parse(report));
  const results = Object.assign({}, ...suites.map((suite) => suite.test_results));
  for (const name of [
    'testReadOnlyStatelessMessage()', 'testRotationAndPolicy()', 'testWasmParity()',
    'testReceiverInterfacesThroughColdProxy()', 'testReceiptWhileProtectedAndFrozen()',
    'testCallbacksOnlyAcknowledgeDelivery()', 'testRejectMalformedReceiptAndUnknownSelector()',
    'testRejectEqualOwnerEvenWithAnotherCommitment()', 'testRejectOldOwnerWithCurrentApprover()',
    'testRejectEqualApproverEvenWithAnotherCommitment()', 'testRejectOldApproverWithCurrentOwner()',
    'testStaleRequestCanBeReplacedAfterExpiry()', 'testInterveningRotationsBelowBothTargetsRemainRecoverable()',
  ]) {
    const result = results[name];
    assert.equal(result?.status, 'Success', `${chain}: ${name}`);
    console.log(`  ${name} passed`);
  }
}

// Optional offline replay by other implementations, using the exact WASM inputs.
if (exportPath) writeFileSync(exportPath, JSON.stringify(vectors));
