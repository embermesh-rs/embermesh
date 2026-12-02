// Verifies tokens, one per line on stdin as "<PUBKEY_HEX> <iat> <token>", with the upstream
// verifyAuthToken, the way the broker calls it (clock pinned to iat).
// Prints "ok <aud>" or "REJECT" per line; exits 1 if any is rejected.
import { verifyAuthToken } from "@michaelhart/meshcore-decoder";
let s = ""; for await (const c of process.stdin) s += c;
let bad = 0;
for (const line of s.split("\n").filter(Boolean)) {
  const [pk, iat, token] = line.split(" ");
  Date.now = () => Number(iat) * 1000;
  const p = await verifyAuthToken(token, pk);
  if (p) console.log("ok " + JSON.stringify(p.aud)); else { console.log("REJECT"); bad = 1; }
}
process.exit(bad);
