import { execFileSync } from "node:child_process";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";

import {
  BASELINE_FORMAT,
  DEFAULT_FILE_LINE_CAP,
  evaluateGuardrails,
  isCfgTestAttributeBody,
  isHandwrittenSizeTrackedFile,
  isProductionRustFile,
  scanRustSource,
  stripNonProductionRust,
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

test("scanRustSource catches production panic!/unreachable!/todo!/unimplemented! and ignores comments, strings, and cfg(test)", () => {
  const source = `
pub fn boom() -> ! {
    // panic!("in comment")
    let _s = "panic!(in string)";
    let _raw = r#"unreachable!("raw")"#;
    panic!("real {}", 1)
}
pub fn never() -> ! {
    unreachable!("never")
}
pub fn later() {
    todo!("later")
}
pub fn missing() {
    unimplemented!()
}
fn my_panic_macro_caller() {}

#[cfg(test)]
mod tests {
    #[test]
    fn t() {
        panic!("test only");
        todo!("test only");
    }
}

#[test]
fn top_level_test() {
    unreachable!("attr test only");
}
`;
  const { panicMacros } = scanRustSource(source, "packages/sample/src/lib.rs");
  assert.deepEqual(
    panicMacros.map((m) => [m.file, m.line, m.macro]),
    [
      ["packages/sample/src/lib.rs", 6, "panic"],
      ["packages/sample/src/lib.rs", 9, "unreachable"],
      ["packages/sample/src/lib.rs", 12, "todo"],
      ["packages/sample/src/lib.rs", 15, "unimplemented"],
    ],
    JSON.stringify(panicMacros),
  );
});

test("evaluateGuardrails excludes panic macros in tests/ test_*/ *_{tests,test}.rs and cfg(test)-only modules", () => {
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
        '#[path = "engine/reuse_panic.rs"]',
        "mod reuse_panic;",
        "#[cfg(test)]",
        "mod tests {",
        "    fn helper() { panic!(\"inline test\"); }",
        "}",
        "pub fn ok() -> u32 { 1 }",
      ].join("\n"),
    );
    fs.writeFileSync(path.join(srcDir, "route_specs.rs"), "pub fn ok() -> u32 { 1 }\n");
    const testBody =
      "pub fn helper() { panic!(\"test\"); todo!(\"test\"); unreachable!(\"test\"); }\n";
    fs.writeFileSync(path.join(srcDir, "tests_panic.rs"), testBody);
    fs.writeFileSync(path.join(srcDir, "test_panic.rs"), testBody);
    fs.writeFileSync(path.join(srcDir, "engine_panic_tests.rs"), testBody);
    fs.writeFileSync(path.join(srcDir, "engine_panic_test.rs"), testBody);
    fs.writeFileSync(path.join(subDir, "reuse_panic.rs"), testBody);

    const written = writeBaseline(root, baselinePath);
    assert.equal(written.panicMacros.sample, 0);
    assert.deepEqual(written.panicMacroFiles, {});

    const clean = evaluateGuardrails(root, baselinePath);
    assert.equal(clean.ok, true, JSON.stringify(clean.errors));
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("evaluateGuardrails gates panic-macro increases with exact file:line, allows decreases, and baseline update passes", () => {
  const root = makeTempWorkspace();
  try {
    // Add a plugin crate to prove plugins/**/src is scanned like packages/**/src.
    fs.writeFileSync(
      path.join(root, "Cargo.toml"),
      `[workspace]\nmembers = ["packages/sample", "plugins/sample-plugin"]\n`,
    );
    fs.mkdirSync(path.join(root, "plugins/sample-plugin/src"), { recursive: true });
    fs.writeFileSync(
      path.join(root, "plugins/sample-plugin/Cargo.toml"),
      `[package]\nname = "sample-plugin"\nversion = "0.1.0"\n`,
    );
    fs.writeFileSync(
      path.join(root, "plugins/sample-plugin/src/lib.rs"),
      `pub fn plugin_boom() -> ! {\n    panic!("plugin")\n}\n`,
    );

    const srcFile = path.join(root, "packages/sample/src/lib.rs");
    const baselinePath = path.join(root, "docs/chassis_guardrails_baseline.json");
    fs.writeFileSync(
      srcFile,
      `pub fn a() -> ! {\n    panic!("a")\n}\npub fn b() -> ! {\n    unreachable!("b")\n}\n`,
    );

    const written = writeBaseline(root, baselinePath);
    assert.equal(written.panicMacros.sample, 2);
    assert.equal(written.panicMacros["sample-plugin"], 1);
    assert.equal(written.panicMacroFiles["packages/sample/src/lib.rs"], 2);
    assert.equal(written.panicMacroFiles["plugins/sample-plugin/src/lib.rs"], 1);

    // 1. Clean baseline passes.
    const clean = evaluateGuardrails(root, baselinePath);
    assert.equal(clean.ok, true, JSON.stringify(clean.errors));
    assert.equal(clean.totalProductionPanicMacros, 3);

    // 2. Decrease passes and emits a tighten hint.
    fs.writeFileSync(srcFile, `pub fn a() -> ! {\n    panic!("a")\n}\n`);
    const decreased = evaluateGuardrails(root, baselinePath);
    assert.equal(decreased.ok, true, JSON.stringify(decreased.errors));
    assert.ok(
      decreased.tightenHints.includes("panicMacros.sample: 2 -> 1"),
      JSON.stringify(decreased.tightenHints),
    );

    // 3. Updating the baseline passes and lowers the ceiling to 1.
    const updated = writeBaseline(root, baselinePath);
    assert.equal(updated.panicMacros.sample, 1);
    assert.equal(updated.panicMacroFiles["packages/sample/src/lib.rs"], 1);
    assert.equal(evaluateGuardrails(root, baselinePath).ok, true);

    // 4. Re-adding an existing-file panic fails naming the exact file:line.
    fs.writeFileSync(
      srcFile,
      `pub fn a() -> ! {\n    panic!("a")\n}\npub fn b() -> ! {\n    unreachable!("b")\n}\n`,
    );
    const restored = evaluateGuardrails(root, baselinePath);
    assert.equal(restored.ok, false);
    assert.ok(
      restored.errors.some(
        (e) =>
          e.includes("[panic-macro regression]") &&
          e.includes("packages/sample/src/lib.rs:2") &&
          e.includes("packages/sample/src/lib.rs:5"),
      ),
      JSON.stringify(restored.errors),
    );

    // 5. A new production file with todo! fails naming that exact new file:line.
    fs.writeFileSync(
      path.join(root, "packages/sample/src/extra.rs"),
      `pub fn extra() {\n    todo!("later")\n}\n`,
    );
    const newFile = evaluateGuardrails(root, baselinePath);
    assert.equal(newFile.ok, false);
    assert.ok(
      newFile.errors.some(
        (e) =>
          e.includes("[panic-macro regression]") &&
          e.includes("packages/sample/src/extra.rs:2 (todo!())") &&
          e.includes("in regressed file(s): packages/sample/src/extra.rs"),
      ),
      JSON.stringify(newFile.errors),
    );

    // 6. Plugin production source is fenced too.
    fs.writeFileSync(
      path.join(root, "plugins/sample-plugin/src/lib.rs"),
      `pub fn plugin_boom() -> ! {\n    panic!("plugin")\n}\npub fn plugin_more() {\n    unimplemented!()\n}\n`,
    );
    const pluginFail = evaluateGuardrails(root, baselinePath);
    assert.equal(pluginFail.ok, false);
    assert.ok(
      pluginFail.errors.some(
        (e) =>
          e.includes("[panic-macro regression]") &&
          e.includes("crate `sample-plugin`") &&
          e.includes("plugins/sample-plugin/src/lib.rs:5 (unimplemented!())"),
      ),
      JSON.stringify(pluginFail.errors),
    );
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("evaluateGuardrails enforces monotonic oversizedFiles ratchet and readable JSON registries", () => {
  const root = makeTempWorkspace();
  try {
    const baselinePath = path.join(root, "docs/chassis_guardrails_baseline.json");
    const bigFile = path.join(root, "packages/sample/src/big.rs");
    const mkLines = (n) => Array.from({ length: n }, (_, i) => `pub const C_${i}: usize = ${i};`).join("\n") + "\n";

    fs.writeFileSync(path.join(root, "packages/sample/src/lib.rs"), "pub mod big;\n");
    fs.writeFileSync(bigFile, mkLines(DEFAULT_FILE_LINE_CAP + 5));

    const written = writeBaseline(root, baselinePath);
    assert.equal(written.fileSizeLineCap, DEFAULT_FILE_LINE_CAP);
    assert.equal(written.oversizedFiles["packages/sample/src/big.rs"], DEFAULT_FILE_LINE_CAP + 5);
    assert.equal(evaluateGuardrails(root, baselinePath).ok, true);

    // 1. Growing a baselined oversized file fails the file-size ratchet.
    fs.writeFileSync(bigFile, mkLines(DEFAULT_FILE_LINE_CAP + 6));
    const grew = evaluateGuardrails(root, baselinePath);
    assert.equal(grew.ok, false);
    assert.ok(
      grew.errors.some(
        (e) => e.includes("[file-size ratchet]") && e.includes("packages/sample/src/big.rs"),
      ),
      JSON.stringify(grew.errors),
    );

    // 2. Shrinking a baselined oversized file passes and emits a tighten hint.
    fs.writeFileSync(bigFile, mkLines(DEFAULT_FILE_LINE_CAP + 2));
    const shrunk = evaluateGuardrails(root, baselinePath);
    assert.equal(shrunk.ok, true, JSON.stringify(shrunk.errors));
    assert.ok(
      shrunk.tightenHints.some((h) => h.includes("oversizedFiles.packages/sample/src/big.rs")),
      JSON.stringify(shrunk.tightenHints),
    );

    // 3. Introducing a brand-new >2000-line file fails the ratchet.
    const newMonolith = path.join(root, "packages/sample/src/new_monolith.rs");
    fs.writeFileSync(newMonolith, mkLines(DEFAULT_FILE_LINE_CAP + 1));
    const newFail = evaluateGuardrails(root, baselinePath);
    assert.equal(newFail.ok, false);
    assert.ok(
      newFail.errors.some(
        (e) => e.includes("[file-size ratchet]") && e.includes("new_monolith.rs"),
      ),
      JSON.stringify(newFail.errors),
    );
    fs.rmSync(newMonolith);

    // 4. Minified >4KB tracked JSON registry fails; pretty-printed JSON passes.
    const registry = path.join(root, "packages/sample/src/registry_static.json");
    const bigObj = { entries: Array.from({ length: 200 }, (_, i) => ({ id: `item_${i}`, name: `Entry ${i}` })) };
    fs.writeFileSync(registry, JSON.stringify(bigObj));
    const minifiedFail = evaluateGuardrails(root, baselinePath);
    assert.equal(minifiedFail.ok, false);
    assert.ok(
      minifiedFail.errors.some(
        (e) => e.includes("[readable-json-registry]") && e.includes("registry_static.json"),
      ),
      JSON.stringify(minifiedFail.errors),
    );

    fs.writeFileSync(registry, `${JSON.stringify(bigObj, null, 2)}\n`);
    const prettyPass = evaluateGuardrails(root, baselinePath);
    assert.equal(prettyPass.ok, true, JSON.stringify(prettyPass.errors));
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("stripNonProductionRust preserves production code after comma-terminated #[cfg(test)] struct fields and initializers", () => {
  const source = `
pub struct Server {
    pub port: u16,
    #[cfg(test)]
    pub test_map: std::collections::HashMap<String, Vec<u8>>,
    #[cfg(test)]
    csrf_token: String
}

pub fn build(port: u16) -> Server {
    Server {
        port,
        #[cfg(test)]
        test_map: Default::default(),
        #[cfg(test)]
        csrf_token: String::new()
    }
}

pub fn must_be_scanned(m: &std::sync::Mutex<u32>, x: Option<u32>) -> u32 {
    let _ = *m.lock().expect("caught");
    x.unwrap()
}
`;
  const { lockPoison, unwraps } = scanRustSource(source, "packages/sample/src/lib.rs");
  assert.equal(lockPoison.length, 1, JSON.stringify(lockPoison));
  assert.equal(lockPoison[0].line, 21);
  assert.equal(unwraps.length, 1, JSON.stringify(unwraps));
  assert.equal(unwraps[0].line, 22);
});

test("isCfgTestAttributeBody and scanRustSource do not strip #[cfg(any(..., test))] production items", () => {
  assert.equal(isCfgTestAttributeBody("cfg(test)"), true);
  assert.equal(isCfgTestAttributeBody('cfg(all(test, target_os = "linux"))'), true);
  assert.equal(isCfgTestAttributeBody("cfg(any(test, all(test, unix)))"), true);
  assert.equal(isCfgTestAttributeBody("cfg(not(test))"), false);
  assert.equal(isCfgTestAttributeBody('cfg(any(target_os = "linux", test))'), false);
  assert.equal(isCfgTestAttributeBody("cfg(any(unix, test))"), false);
  assert.equal(
    isCfgTestAttributeBody('cfg(all(unix, any(not(target_os = "linux"), test)))'),
    false,
  );

  const source = `
#[cfg(any(target_os = "linux", test))]
pub fn linux_prod_helper(x: Option<u32>) -> u32 {
    x.unwrap()
}

#[cfg(all(unix, any(not(target_os = "linux"), test)))]
pub fn non_linux_unix_helper() -> ! {
    panic!("still compiled on macOS")
}

#[cfg(all(test, target_os = "linux"))]
fn linux_test_only(x: Option<u32>) -> u32 {
    x.unwrap()
}
`;
  const { unwraps, panicMacros } = scanRustSource(source, "packages/sample/src/lib.rs");
  assert.deepEqual(
    unwraps.map((u) => u.line),
    [4],
    JSON.stringify(unwraps),
  );
  assert.deepEqual(
    panicMacros.map((p) => [p.line, p.macro]),
    [[9, "panic"]],
    JSON.stringify(panicMacros),
  );
});

test("scanRustSource handles escaped single-quote char literals, nested-paren Condvar waits, and bracket/brace panic macros", () => {
  const source = `
pub fn char_escape_and_macros(c: char, x: Option<u32>) -> u32 {
    let _is_quote = c == '\\'' || c == '\\\\' || c == '\\n';
    let _after = x.unwrap();
    if _is_quote {
        panic!["bracket panic"];
    }
    if c == 'a' {
        unreachable!{"brace unreachable"};
    }
    if c == 'b' {
        todo!["bracket todo"];
    }
    unimplemented!{"brace unimplemented"}
}

pub fn condvar_poisons(cv: &std::sync::Condvar, m: &std::sync::Mutex<bool>) {
    let g1 = m.lock().unwrap_or_else(|p| p.into_inner());
    let _ = cv.wait_timeout(g1, std::time::Duration::from_secs(1)).expect("wt");
    let g2 = m.lock().unwrap_or_else(|p| p.into_inner());
    let _ = cv.wait_while(g2, |ready| !*ready).unwrap();
    let g3 = m.lock().unwrap_or_else(|p| p.into_inner());
    let _ = cv
        .wait_timeout_while(g3, std::time::Duration::from_millis(50), |ready| !*ready)
        .expect("wtw");
}
`;
  const stripped = stripNonProductionRust(source);
  assert.ok(!stripped.includes("'"), `escaped char literal leaked quote: ${stripped}`);

  const { lockPoison, unwraps, panicMacros } = scanRustSource(source, "packages/sample/src/lib.rs");
  assert.deepEqual(
    lockPoison.map((l) => [l.method, l.panicOp]),
    [
      ["wait_timeout", "expect"],
      ["wait_while", "unwrap"],
      ["wait_timeout_while", "expect"],
    ],
    JSON.stringify(lockPoison),
  );
  assert.deepEqual(
    unwraps.map((u) => u.line),
    [4, 21],
    JSON.stringify(unwraps),
  );
  assert.deepEqual(
    panicMacros.map((p) => [p.line, p.macro]),
    [
      [6, "panic"],
      [9, "unreachable"],
      [12, "todo"],
      [14, "unimplemented"],
    ],
    JSON.stringify(panicMacros),
  );
});

test("evaluateGuardrails ignores target-* and target_* build dirs in both git and non-git workspaces", () => {
  const root = makeTempWorkspace();
  try {
    const baselinePath = path.join(root, "docs/chassis_guardrails_baseline.json");
    fs.writeFileSync(
      path.join(root, "packages/sample/src/lib.rs"),
      "pub fn ok() -> u32 { 1 }\n",
    );
    writeBaseline(root, baselinePath);

    // Populate untracked target-clippy and target_differential with oversized Rust + minified JSON.
    const clippyDir = path.join(root, "packages/sample/target-clippy/debug/build/out");
    const diffDir = path.join(root, "packages/sample/target_differential/debug");
    fs.mkdirSync(clippyDir, { recursive: true });
    fs.mkdirSync(diffDir, { recursive: true });
    const hugeBindgen =
      Array.from({ length: DEFAULT_FILE_LINE_CAP + 50 }, () => "pub fn x() { None::<u32>.unwrap(); panic!(); }").join("\n") +
      "\n";
    fs.writeFileSync(path.join(clippyDir, "bindgen.rs"), hugeBindgen);
    const minifiedJson = JSON.stringify({
      entries: Array.from({ length: 200 }, (_, i) => ({ id: `fp_${i}`, hash: "abcdef0123456789" })),
    });
    fs.writeFileSync(path.join(diffDir, "fingerprint.json"), minifiedJson);

    // 1. Non-git fallback must ignore target-* / target_* directories.
    assert.equal(isProductionRustFile("packages/sample/target-clippy/src/bindgen.rs"), false);
    assert.equal(isProductionRustFile("packages/sample/target_differential/src/bindgen.rs"), false);
    const nonGitRes = evaluateGuardrails(root, baselinePath);
    assert.equal(nonGitRes.ok, true, JSON.stringify(nonGitRes.errors));

    // 2. Git repo mode (using git ls-files) must also ignore target-* / target_* and gitignored scratch.
    execFileSync("git", ["-C", root, "init", "-q"]);
    fs.writeFileSync(path.join(root, ".gitignore"), "target-*/\ntarget_*/\nignored_scratch/\n");
    fs.mkdirSync(path.join(root, "packages/sample/ignored_scratch"), { recursive: true });
    fs.writeFileSync(path.join(root, "packages/sample/ignored_scratch/big.rs"), hugeBindgen);
    fs.writeFileSync(path.join(root, "packages/sample/ignored_scratch/min.json"), minifiedJson);
    execFileSync("git", [
      "-C",
      root,
      "add",
      "Cargo.toml",
      ".gitignore",
      "packages/sample/Cargo.toml",
      "packages/sample/src/lib.rs",
      "contracts/resource_policy_v1.json",
      "docs/chassis_guardrails_baseline.json",
    ]);

    const gitRes = evaluateGuardrails(root, baselinePath);
    assert.equal(gitRes.ok, true, JSON.stringify(gitRes.errors));
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("guardrails exclude cargo alternate target-* directories while keeping target-*.ts source files tracked", () => {
  assert.equal(
    isProductionRustFile("packages/tofu-db/target-clippy/debug/build/out/src/gen.rs"),
    false,
  );
  assert.equal(
    isProductionRustFile("packages/tofu-db/target-differential/src/generated.rs"),
    false,
  );
  assert.equal(
    isHandwrittenSizeTrackedFile("packages/tofu-db/target-clippy/debug/huge.rs"),
    false,
  );
  assert.equal(
    isHandwrittenSizeTrackedFile("packages/tofu-db/target-differential/out.js"),
    false,
  );
  // A source file whose basename starts with `target-` must remain tracked.
  assert.equal(
    isHandwrittenSizeTrackedFile("frontend/src/target-helper.ts"),
    true,
  );

  const root = makeTempWorkspace();
  try {
    const baselinePath = path.join(root, "docs/chassis_guardrails_baseline.json");
    fs.writeFileSync(
      path.join(root, "packages/sample/src/lib.rs"),
      "pub fn ok() -> u32 { 1 }\n",
    );
    writeBaseline(root, baselinePath);

    // Populate alternate target-* dirs inside the crate and at workspace root
    // with oversized Rust, unwraps, lock-poison panics, minified JSON, and Python.
    const altDirs = [
      path.join(root, "packages/sample/target-clippy/debug/build/src"),
      path.join(root, "packages/sample/target-differential/debug"),
      path.join(root, "target-clippy/debug"),
    ];
    for (const dir of altDirs) {
      fs.mkdirSync(dir, { recursive: true });
    }
    const hugePanicRs =
      Array.from({ length: DEFAULT_FILE_LINE_CAP + 50 }, (_, i) => `pub const X_${i}: usize = ${i};`).join("\n") +
      "\npub fn bad(m: &std::sync::Mutex<u32>) -> u32 { *m.lock().unwrap() }\n";
    fs.writeFileSync(
      path.join(root, "packages/sample/target-clippy/debug/build/src/gen.rs"),
      hugePanicRs,
    );
    fs.writeFileSync(
      path.join(root, "packages/sample/target-differential/debug/huge.rs"),
      hugePanicRs,
    );
    const bigObj = { entries: Array.from({ length: 200 }, (_, i) => ({ id: `k_${i}` })) };
    fs.writeFileSync(
      path.join(root, "packages/sample/target-clippy/debug/build/src/meta.json"),
      JSON.stringify(bigObj),
    );
    fs.writeFileSync(
      path.join(root, "target-clippy/debug/build_helper.py"),
      "print('cargo artifact')\n",
    );

    const res = evaluateGuardrails(root, baselinePath);
    assert.equal(res.ok, true, JSON.stringify(res.errors));
    assert.equal(res.totalProductionUnwraps, 0);
    assert.equal(res.totalProductionLockPoison, 0);
    assert.equal(res.pythonFiles, 0);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("lock-poison regression diagnostic prioritizes typed error propagation over blind into_inner()", () => {
  const root = makeTempWorkspace();
  try {
    const srcFile = path.join(root, "packages/sample/src/lib.rs");
    const baselinePath = path.join(root, "docs/chassis_guardrails_baseline.json");
    fs.writeFileSync(srcFile, "pub fn ok() -> u32 { 1 }\n");
    writeBaseline(root, baselinePath);

    fs.writeFileSync(
      srcFile,
      `pub fn bad(m: &std::sync::Mutex<u32>) -> u32 { *m.lock().expect("poison") }\n`,
    );
    const res = evaluateGuardrails(root, baselinePath);
    assert.equal(res.ok, false);
    const lockErr = res.errors.find((e) => e.includes("[lock-poison regression]"));
    assert.ok(lockErr, JSON.stringify(res.errors));
    assert.match(lockErr, /return a typed error/i);
    assert.match(lockErr, /propagat/i);
    assert.doesNotMatch(lockErr, /Use `\.unwrap_or_else\(\|p\| p\.into_inner\(\)\)` or return a typed error/);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});
