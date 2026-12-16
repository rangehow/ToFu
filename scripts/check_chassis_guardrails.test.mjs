import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";

import {
  BASELINE_FORMAT,
  evaluateGuardrails,
  isProductionRustFile,
  scanRustSource,
  writeBaseline,
} from "./check_chassis_guardrails.mjs";

function makeTempWorkspace() {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "tofu-guardrails-test-"));
  fs.mkdirSync(path.join(root, "packages/sample/src"), { recursive: true });
  fs.mkdirSync(path.join(root, "contracts"), { recursive: true });
  fs.writeFileSync(
    path.join(root, "Cargo.toml"),
    `[workspace]\nmembers = ["packages/sample"]\n`,
  );
  fs.writeFileSync(
    path.join(root, "packages/sample/Cargo.toml"),
    `[package]\nname = "sample"\nversion = "0.1.0"\n`,
  );
  fs.writeFileSync(
    path.join(root, "contracts/resource_policy_v1.json"),
    JSON.stringify(
      {
        contract_version: "tofu.resource-policy/v1",
        process_priority: { class: "fixed" },
        runtime_parallelism: { class: "unlimited" },
        launch_settings: {
          TOFU_TEST_SETTING: {
            class: "retention",
            policy_owner: "runtime_guards",
            defaults: { personal: 1, distributed: 2 },
          },
        },
      },
      null,
      2,
    ),
  );
  return root;
}

test("scanRustSource catches production lock poison panics and ignores tests/comments/strings", () => {
  const source = `
pub fn safe(m: &std::sync::Mutex<u32>) -> u32 {
    // m.lock().unwrap() in comment must be ignored
    let _msg = "m.lock().expect(\\"string\\") and x.unwrap()";
    let _raw = r#"m.read().unwrap()"#;
    *m.lock().unwrap_or_else(|p| p.into_inner())
}

pub fn bad(m: &std::sync::Mutex<u32>, rw: &std::sync::RwLock<u32>) -> u32 {
    let a = *m.lock().expect("poison panic");
    let b = *rw
        .write()
        .unwrap();
    a + b
}

#[cfg(test)]
mod tests {
    #[test]
    fn allowed_in_tests() {
        let m = std::sync::Mutex::new(1);
        let _ = *m.lock().unwrap();
        let _ = Some(1).unwrap();
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    fn helper() {
        let _ = Some(2).unwrap();
    }
}
`;
  const { lockPoison, unwraps } = scanRustSource(source, "packages/sample/src/lib.rs");
  assert.equal(lockPoison.length, 2, JSON.stringify(lockPoison));
  assert.equal(lockPoison[0].method, "lock");
  assert.equal(lockPoison[0].panicOp, "expect");
  assert.equal(lockPoison[0].line, 10);
  assert.equal(lockPoison[1].method, "write");
  assert.equal(lockPoison[1].panicOp, "unwrap");
  assert.equal(unwraps.length, 1, JSON.stringify(unwraps));
});

test("evaluateGuardrails blocks lock-poison, unwrap ratchet, resource-policy drift, and Python regression", () => {
  const root = makeTempWorkspace();
  try {
    const srcFile = path.join(root, "packages/sample/src/lib.rs");
    const baselinePath = path.join(root, "docs/chassis_guardrails_baseline.json");

    fs.writeFileSync(
      srcFile,
      `pub fn ok(m: &std::sync::Mutex<u32>) -> u32 {\n    *m.lock().unwrap_or_else(|p| p.into_inner())\n}\n`,
    );
    const written = writeBaseline(root, baselinePath);
    assert.equal(written.format, BASELINE_FORMAT);
    assert.equal(written.lockPoison.sample, 0);
    assert.equal(written.unwrapCounts.sample, 0);

    // 1. Clean baseline passes.
    const clean = evaluateGuardrails(root, baselinePath);
    assert.equal(clean.ok, true, JSON.stringify(clean.errors));

    // 2. Adding a production Mutex .lock().expect() fails lock-poison gate.
    fs.writeFileSync(
      srcFile,
      `pub fn bad(m: &std::sync::Mutex<u32>) -> u32 {\n    *m.lock().expect("boom")\n}\n`,
    );
    const lockFail = evaluateGuardrails(root, baselinePath);
    assert.equal(lockFail.ok, false);
    assert.ok(
      lockFail.errors.some((e) => e.includes("[lock-poison regression]")),
      JSON.stringify(lockFail.errors),
    );

    // 3. Adding a production .unwrap() fails unwrap ratchet gate.
    fs.writeFileSync(
      srcFile,
      `pub fn bad_opt(x: Option<u32>) -> u32 {\n    x.unwrap()\n}\n`,
    );
    const unwrapFail = evaluateGuardrails(root, baselinePath);
    assert.equal(unwrapFail.ok, false);
    assert.ok(
      unwrapFail.errors.some((e) => e.includes("[unwrap-ratchet regression]")),
      JSON.stringify(unwrapFail.errors),
    );

    // 4. Restoring clean Rust but adding an invalid resource_policy class fails.
    fs.writeFileSync(
      srcFile,
      `pub fn ok(m: &std::sync::Mutex<u32>) -> u32 {\n    *m.lock().unwrap_or_else(|p| p.into_inner())\n}\n`,
    );
    fs.writeFileSync(
      path.join(root, "contracts/resource_policy_v1.json"),
      JSON.stringify({
        contract_version: "tofu.resource-policy/v1",
        process_priority: { class: "fixed" },
        runtime_parallelism: { class: "fixed" },
        launch_settings: {
          TOFU_BAD: {
            class: "hardware_cap",
            policy_owner: "bad",
            defaults: { personal: 1, distributed: 1 },
          },
        },
      }),
    );
    const policyFail = evaluateGuardrails(root, baselinePath);
    assert.equal(policyFail.ok, false);
    assert.ok(
      policyFail.errors.some((e) => e.includes("runtime_parallelism.class")),
      JSON.stringify(policyFail.errors),
    );
    assert.ok(
      policyFail.errors.some((e) => e.includes("TOFU_BAD.class")),
      JSON.stringify(policyFail.errors),
    );

    // 5. Stray Python file fails zero-python regression gate.
    fs.writeFileSync(path.join(root, "stray_helper.py"), "print('nope')\n");
    const pyFail = evaluateGuardrails(root, baselinePath);
    assert.equal(pyFail.ok, false);
    assert.ok(
      pyFail.errors.some((e) => e.includes("[zero-python regression]")),
      JSON.stringify(pyFail.errors),
    );
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("isProductionRustFile excludes tests_*.rs / test_*.rs / *_test_support.rs while guarding production files", () => {
  assert.equal(
    isProductionRustFile("packages/tofu-db/src/authority_gc_online/tests_capture.rs"),
    false,
  );
  assert.equal(
    isProductionRustFile("packages/tofu-db/src/authority_gc_online/tests_fault.rs"),
    false,
  );
  assert.equal(
    isProductionRustFile("packages/tofu-db/src/test_stop_vfs.rs"),
    false,
  );
  assert.equal(
    isProductionRustFile("packages/tofu-db/src/native_checkpoint_test_support.rs"),
    false,
  );
  assert.equal(
    isProductionRustFile("packages/tofu-core-utils/src/network_auth/route_specs.rs"),
    true,
  );
  assert.equal(
    isProductionRustFile("packages/tofu-db/src/authority_gc_online.rs"),
    true,
  );
});

test("evaluateGuardrails excludes tests_*.rs and cfg(test)-only modules while blocking production lock panics", () => {
  const root = makeTempWorkspace();
  try {
    const srcDir = path.join(root, "packages/sample/src");
    const subDir = path.join(srcDir, "engine");
    fs.mkdirSync(subDir, { recursive: true });
    const baselinePath = path.join(root, "docs/chassis_guardrails_baseline.json");

    fs.writeFileSync(
      path.join(srcDir, "lib.rs"),
      [
        "mod route_specs;",
        "#[cfg(test)]",
        "mod tests_capture;",
        "#[cfg(test)]",
        "mod test_vfs_fixture;",
        "#[cfg(test)]",
        '#[path = "engine/reuse_specs.rs"]',
        "mod reuse_specs;",
        "pub fn safe(m: &std::sync::Mutex<u32>) -> u32 {",
        "    *m.lock().unwrap_or_else(|p| p.into_inner())",
        "}",
      ].join("\n"),
    );
    fs.writeFileSync(
      path.join(srcDir, "route_specs.rs"),
      "pub fn ok() -> u32 { 1 }\n",
    );
    // Test-only files with .lock().unwrap() and .unwrap() must be ignored.
    const testOnlyBody =
      "pub fn helper(m: &std::sync::Mutex<u32>) -> u32 { let _ = Some(1).unwrap(); *m.lock().unwrap() }\n";
    fs.writeFileSync(path.join(srcDir, "tests_capture.rs"), testOnlyBody);
    fs.writeFileSync(path.join(srcDir, "test_vfs_fixture.rs"), testOnlyBody);
    fs.writeFileSync(path.join(subDir, "reuse_specs.rs"), testOnlyBody);

    const written = writeBaseline(root, baselinePath);
    assert.equal(written.lockPoison.sample, 0);
    assert.equal(written.unwrapCounts.sample, 0);

    const clean = evaluateGuardrails(root, baselinePath);
    assert.equal(clean.ok, true, JSON.stringify(clean.errors));

    // Adding a real production .lock().unwrap() in route_specs.rs must be 100% blocked.
    fs.writeFileSync(
      path.join(srcDir, "route_specs.rs"),
      "pub fn bad(m: &std::sync::Mutex<u32>) -> u32 { *m.lock().unwrap() }\n",
    );
    const blocked = evaluateGuardrails(root, baselinePath);
    assert.equal(blocked.ok, false);
    assert.ok(
      blocked.errors.some(
        (e) =>
          e.includes("[lock-poison regression]") &&
          e.includes("packages/sample/src/route_specs.rs"),
      ),
      JSON.stringify(blocked.errors),
    );
    assert.ok(
      blocked.errors.some((e) => e.includes("[unwrap-ratchet regression]")),
      JSON.stringify(blocked.errors),
    );
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});
