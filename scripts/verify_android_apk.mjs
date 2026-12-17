// Read-only post-build verification. Only the public certificate pin is an input.
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { createReadStream, readFileSync } from "node:fs";
import { resolve } from "node:path";

async function digest(file) {
  const hash = createHash("sha256");
  for await (const chunk of createReadStream(file)) hash.update(chunk);
  return hash.digest("hex");
}

function runSdk(command, ...args) {
  return execFileSync(command, args, {
    encoding: "utf8", stdio: ["ignore", "pipe", "inherit"],
  });
}

async function verify([variant, file, pin, ...extra]) {
  const debug = variant === "debug";
  const expected = pin?.replaceAll(":", "").toLowerCase();
  if (!file || extra.length || (debug ? pin !== undefined : variant !== "release" || !/^[a-f0-9]{64}$/.test(expected))) {
    throw new Error("Usage: verify_android_apk.mjs debug <apk> | release <apk> <public certificate SHA-256>");
  }
  const apk = resolve(file);
  const gradle = readFileSync(new URL("../android/app/build.gradle.kts", import.meta.url), "utf8");
  const version = gradle.match(/^\s*versionName\s*=\s*"([^"]+)"/m)?.[1];
  const build = gradle.match(/^\s*versionCode\s*=\s*(\d+)\s*$/m)?.[1];
  if (!version || !build) throw new Error("Missing Android Gradle version");
  const applicationId = debug ? "com.tofu.client.debug" : "com.tofu.client";
  const versionName = debug ? version + "-debug" : version;

  const sha256 = await digest(apk);
  const certs = runSdk("apksigner", "verify", "--print-certs", apk);
  const pins = [...certs.matchAll(/^Signer #(\d+) certificate SHA-256 digest: ([a-f0-9]{64})\s*$/gim)];
  const subjects = [...certs.matchAll(/^Signer #(\d+) certificate DN: (.+)$/gm)];
  if (pins.length !== 1 || subjects.length !== 1 || pins[0][1] !== "1" || subjects[0][1] !== "1") {
    throw new Error("Expected exactly one APK signer");
  }
  const signerSha256 = pins[0][2].toLowerCase();
  if (debug !== /Android Debug/i.test(subjects[0][2]) || (!debug && signerSha256 !== expected)) {
    throw new Error("APK certificate does not match the requested build");
  }

  const badging = runSdk("aapt", "dump", "badging", apk);
  const packages = [...badging.matchAll(/^package: (.+)$/gm)];
  const pkg = packages[0]?.[1] ?? "";
  if (packages.length !== 1 || pkg.match(/\bname='([^']+)'/)?.[1] !== applicationId ||
      pkg.match(/\bversionName='([^']+)'/)?.[1] !== versionName ||
      pkg.match(/\bversionCode='(\d+)'/)?.[1] !== build ||
      /^application-debuggable\b/m.test(badging) !== debug) {
    throw new Error("Unexpected APK identity, version or debuggable flag");
  }
  if (await digest(apk) !== sha256) throw new Error("APK changed during verification");
  return { variant, applicationId, versionName, versionCode: Number(build), signerSha256, sha256 };
}

try {
  console.log(JSON.stringify(await verify(process.argv.slice(2))));
} catch (error) {
  console.error(error.message);
  process.exitCode = 1;
}
