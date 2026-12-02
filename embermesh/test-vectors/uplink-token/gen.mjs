// Generates vectors.json for embermesh/src/uplink/token.rs with the UPSTREAM minting and verifying code
// (@michaelhart/meshcore-decoder 0.2.1, the library the pinned meshcore-mqtt-broker uses).
// Run inside the embermesh-hil-meshcore-auth image; see run.sh. Seeds are fixed test values, never a
// real node identity. Ed25519 here is deterministic, so the output is reproducible byte for byte.
import { createHash } from "node:crypto";
import { createAuthToken, verifyAuthToken, Ed25519SignatureVerifier } from "@michaelhart/meshcore-decoder";

const SEEDS = {
  a: "42".repeat(32),
  b: Buffer.from(Array.from({ length: 32 }, (_, i) => i)).toString("hex"),
};
const CASES = [
  { name: "basic", seed: "a", aud: "mqtt.example.test", iat: 1700000000, exp: 1700003600 },
  { name: "other_key", seed: "b", aud: "mqtt.example.test", iat: 1700000000, exp: 1700003600 },
  { name: "empty_aud", seed: "a", aud: "", iat: 1700000000, exp: 1700003600 },
  { name: "min_iat", seed: "a", aud: "x", iat: 1, exp: 2 },
  { name: "max_u32", seed: "a", aud: "x", iat: 4294967294, exp: 4294967295 },
  { name: "escapes", seed: "a", aud: 'q"b\\s/\b\f\n\r\t\u0001\u001f\u007f', iat: 1700000000, exp: 1700003600 },
  { name: "utf8", seed: "a", aud: "café ü€ \u{1F600}", iat: 1700000000, exp: 1700003600 },
  { name: "long_aud", seed: "a", aud: "h".repeat(150) + ".example.test", iat: 1700000000, exp: 1700003600 },
];

// `fit_max`: the longest 'h' audience whose token still fits in TOKEN_MAX (512) bytes.
{
  const privateKey = expand(SEEDS.a);
  const publicKey = (await Ed25519SignatureVerifier.derivePublicKey(privateKey)).toUpperCase();
  let n = 1;
  for (;; n++) {
    const t = await createAuthToken({ publicKey, aud: "h".repeat(n + 1), iat: 1700000000, exp: 1700003600 }, privateKey, publicKey);
    if (t.length > 512) break;
  }
  CASES.push({ name: "fit_max", seed: "a", aud: "h".repeat(n), iat: 1700000000, exp: 1700003600 });
}

function expand(seedHex) {
  const h = createHash("sha512").update(Buffer.from(seedHex, "hex")).digest(); // orlp ed25519_create_keypair
  h[0] &= 248; h[31] &= 63; h[31] |= 64;
  return h.toString("hex").toUpperCase();
}

const realNow = Date.now;
const out = [];
for (const c of CASES) {
  const seed = SEEDS[c.seed];
  const privateKey = expand(seed);
  const publicKey = (await Ed25519SignatureVerifier.derivePublicKey(privateKey)).toUpperCase();
  // Claim order is the order of the object literal: publicKey, aud, iat, exp.
  const token = await createAuthToken({ publicKey, aud: c.aud, iat: c.iat, exp: c.exp }, privateKey, publicKey);
  Date.now = () => c.iat * 1000; // the verifier checks exp against the wall clock
  const payload = await verifyAuthToken(token, publicKey);
  Date.now = realNow;
  const ok = payload !== null && payload.aud === c.aud && payload.iat === c.iat && payload.exp === c.exp;
  if (!ok) throw new Error(`upstream verifier rejected ${c.name}`);
  out.push({ name: c.name, seed, public_key: publicKey, aud: c.aud, iat: c.iat, exp: c.exp, token, upstream_verified: true });
}
console.log(JSON.stringify(out, null, 2));
