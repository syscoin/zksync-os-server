import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';

const raw = readFileSync(0, 'utf8').trim();
const verify = async () => {
  const length = raw.length / 2;
  if (!/^(?:[a-f0-9]{2})+$/.test(raw) ||
      ![548, 564, 580, 5777].includes(length - 112)) return false;
  const data = Buffer.from(raw, 'hex');
  if (!createHash('sha256').update(data.subarray(64, 112)).digest().equals(data.subarray(0, 32))) return false;
  const wasm = readFileSync(process.argv[2]);
  if (createHash('sha256').update(wasm).digest('hex') !==
      'f64e216d9bf76a961507b1524d617e6eea2c65d59765aff8e69aa7f3ce0a119e') {
    throw new Error('Unexpected SHRINCS verifier artifact');
  }
  const { instance } = await WebAssembly.instantiate(wasm);
  const m = instance.exports;
  // Select the private zkSYS signature context. verify_proof reads its public
  // key from the input, independently of this disposable session seed.
  new Uint8Array(m.memory.buffer).set(Buffer.alloc(48, 0xc8), m.input());
  if (m.initialize(0, 0, 8) !== 1) throw new Error('SHRINCS verifier initialization failed');
  new Uint8Array(m.memory.buffer).set(data.subarray(32, 64), m.input());
  new Uint8Array(m.memory.buffer).set(data.subarray(64), m.proof_input());
  return m.verify_proof(length - 64) === 1;
};
process.stdout.write((await verify()) ? 'valid' : 'invalid');
