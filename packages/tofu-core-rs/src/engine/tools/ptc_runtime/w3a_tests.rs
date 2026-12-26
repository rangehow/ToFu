use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use serde_json::{json, Value};

use super::*;

struct W3aBridge;

impl PtcHostBridge for W3aBridge {
    fn is_read_only(&self, tool_name: &str) -> bool {
        tool_name != "mutate_thing"
    }

    fn invoke_tool(&self, tool_name: &str, args: &Value, call_index: usize) -> PtcChildOutcome {
        match tool_name {
            "echo_num" => PtcChildOutcome {
                call_id: format!("w3a-{call_index}"),
                name: tool_name.into(),
                output: json!({"v": args["n"].as_i64().unwrap_or(0) * 10}).to_string(),
                is_error: false,
                read_only: true,
            },
            "mutate_thing" => PtcChildOutcome {
                call_id: format!("w3a-{call_index}"),
                name: tool_name.into(),
                output: json!({"mutated": args["id"]}).to_string(),
                is_error: false,
                read_only: false,
            },
            _ => PtcChildOutcome {
                call_id: format!("w3a-{call_index}"),
                name: tool_name.into(),
                output: "unknown tool".into(),
                is_error: true,
                read_only: true,
            },
        }
    }

    fn search_catalog(&self, args: &Value) -> Value {
        json!({"status": "ok", "query": args["query"], "items": []})
    }
}

#[test]
fn scan_template_expr_end_rejects_deeply_nested_templates_without_stack_overflow() {
    let deep = format!("return {}1{};", "`${".repeat(3000), "}`".repeat(3000));
    assert!(deep.len() < PTC_MAX_SOURCE_BYTES);
    let res = execute_ptc_program(&deep, &W3aBridge);
    assert_eq!(res.status, "error");
    assert!(
        res.error
            .as_deref()
            .unwrap_or("")
            .contains("maximum nesting depth exceeded"),
        "{:?}",
        res.error
    );
}

#[test]
fn parser_rejects_deep_binary_and_postfix_chains_without_stack_overflow() {
    let cases = [
        ("binary_add_5000", format!("return {}1;", "1+".repeat(5000))),
        (
            "member_chain_5000",
            format!("const a = {{}}; return a{};", ".b".repeat(5000)),
        ),
        (
            "assign_member_chain_5000",
            format!("const a = {{}}; a{} = 1;", ".b".repeat(5000)),
        ),
        (
            "call_chain_5000",
            format!("const f = () => f; return f{};", "()".repeat(5000)),
        ),
        (
            "index_chain_5000",
            format!("const a = []; return a{};", "[0]".repeat(5000)),
        ),
    ];
    for (label, src) in cases {
        assert!(src.len() < PTC_MAX_SOURCE_BYTES, "{label}");
        let res = execute_ptc_program(&src, &W3aBridge);
        assert_eq!(res.status, "error", "{label}");
        assert!(
            res.error
                .as_deref()
                .unwrap_or("")
                .contains("maximum nesting depth exceeded"),
            "{label}: {:?}",
            res.error
        );
    }
}

#[test]
fn iterative_drop_and_eval_depth_handle_deep_ast_and_values() {
    // 1. Directly construct 10,000-deep left-associative Binary, Member, and Stmt::If chains
    // bypassing the parser: VM must return a clean depth error and Drop must not overflow.
    let mut deep_bin = Expr::Number(1.0);
    for _ in 0..10_000 {
        deep_bin = Expr::Binary {
            op: BinOp::Add,
            left: Box::new(deep_bin),
            right: Box::new(Expr::Number(1.0)),
        };
    }
    let mut vm = Vm::new(&W3aBridge);
    let bin_res = vm.eval_expr(&deep_bin);
    assert!(
        matches!(bin_res, Err(EvalSignal::Fatal(ref msg)) if msg.contains("evaluation depth")),
        "{bin_res:?}"
    );
    drop(deep_bin);

    let mut deep_member = Expr::Ident("a".into());
    for _ in 0..10_000 {
        deep_member = Expr::Member {
            object: Box::new(deep_member),
            prop: "b".into(),
            optional: false,
        };
    }
    let loc_res = vm.eval_location(&deep_member);
    assert!(
        matches!(loc_res, Err(EvalSignal::Fatal(ref msg)) if msg.contains("evaluation depth")),
        "{loc_res:?}"
    );
    drop(deep_member);

    let mut deep_stmt = Stmt::Return(Some(Expr::Number(1.0)));
    for _ in 0..10_000 {
        deep_stmt = Stmt::If {
            cond: Expr::Bool(true),
            then_br: Box::new(deep_stmt),
            else_br: None,
        };
    }
    let stmt_res = vm.exec_stmt(&deep_stmt);
    assert!(
        matches!(stmt_res, Err(EvalSignal::Fatal(ref msg)) if msg.contains("evaluation depth")),
        "{stmt_res:?}"
    );
    drop(deep_stmt);

    // 2. Drop 10,000-deep JsValue Array, Object, and Promise chains iteratively.
    let mut deep_arr = JsValue::Number(1.0);
    for _ in 0..10_000 {
        deep_arr = JsValue::Array(JsArray::new(vec![deep_arr]));
    }
    assert!(deep_arr.to_serde().is_err());
    drop(deep_arr);

    let mut deep_obj = JsValue::Number(1.0);
    for _ in 0..10_000 {
        let mut map = BTreeMap::new();
        map.insert("x".into(), deep_obj);
        deep_obj = JsValue::Object(JsObject::new(map));
    }
    assert!(deep_obj.to_serde().is_err());
    drop(deep_obj);

    let mut deep_promise = JsValue::Number(1.0);
    for _ in 0..10_000 {
        deep_promise = JsValue::Promise(JsPromise::new(PromiseState::Fulfilled(deep_promise)));
    }
    assert!(deep_promise.to_serde().is_err());
    drop(deep_promise);
}

#[test]
fn deeply_nested_values_and_cycles_fail_cleanly_in_serde_and_string() {
    let deep_return = execute_ptc_program(
        r#"let a = []; for (let i = 0; i < 400; i++) a = [a]; return a;"#,
        &W3aBridge,
    );
    assert_eq!(deep_return.status, "error");
    assert!(
        deep_return
            .error
            .as_deref()
            .unwrap_or("")
            .contains("nesting depth exceeded"),
        "{:?}",
        deep_return.error
    );

    let deep_str = execute_ptc_program(
        r#"let a = []; for (let i = 0; i < 400; i++) a = [a]; return String(a);"#,
        &W3aBridge,
    );
    assert_eq!(deep_str.status, "error");
    assert!(
        deep_str
            .error
            .as_deref()
            .unwrap_or("")
            .contains("nesting depth"),
        "{:?}",
        deep_str.error
    );

    let deep_exact = execute_ptc_program(
        r#"const s = "[".repeat(120) + "1" + "]".repeat(120); return tools.parseJSON(s);"#,
        &W3aBridge,
    );
    assert_eq!(deep_exact.status, "error");
    assert!(
        deep_exact
            .error
            .as_deref()
            .unwrap_or("")
            .contains("nesting depth exceeded"),
        "{:?}",
        deep_exact.error
    );

    let deep_json = execute_ptc_program(
        r#"const s = "[".repeat(100) + "1" + "]".repeat(100); return JSON.parse(s);"#,
        &W3aBridge,
    );
    assert_eq!(deep_json.status, "error");
    assert!(
        deep_json
            .error
            .as_deref()
            .unwrap_or("")
            .contains("nesting depth exceeded"),
        "{:?}",
        deep_json.error
    );

    let cyclic_arr = execute_ptc_program(r#"const a = []; a.push(a); return a;"#, &W3aBridge);
    assert_eq!(cyclic_arr.status, "error");
    assert!(
        cyclic_arr
            .error
            .as_deref()
            .unwrap_or("")
            .contains("circular"),
        "{:?}",
        cyclic_arr.error
    );

    let cyclic_obj = execute_ptc_program(
        r#"const o = {}; o.self = o; return JSON.stringify(o);"#,
        &W3aBridge,
    );
    assert_eq!(cyclic_obj.status, "error");
    assert!(
        cyclic_obj
            .error
            .as_deref()
            .unwrap_or("")
            .contains("circular"),
        "{:?}",
        cyclic_obj.error
    );

    let cyclic_join = execute_ptc_program(
        r#"
        const a = [1];
        a.push(a);
        a.push(2);
        const b = [];
        b.push(b);
        return [a.join("-"), String(b)];
        "#,
        &W3aBridge,
    );
    assert_eq!(cyclic_join.status, "ok", "{:?}", cyclic_join.error);
    assert_eq!(cyclic_join.value, json!(["1--2", ""]));
}

#[test]
fn memory_ceilings_enforced_in_write_location_set_split_match_and_case() {
    for (label, code) in [
        (
            "write_location_object_growth",
            r#"const s = "a".repeat(300000); const o = {}; for (let i = 0; i < 10; i++) o["k" + i] = s; return Object.keys(o).length;"#,
        ),
        (
            "write_location_array_growth",
            r#"const s = "a".repeat(300000); const a = []; for (let i = 0; i < 10; i++) a[a.length] = s; return a.length;"#,
        ),
        (
            "write_location_dag_amplification",
            r#"let o = {x: 1}; for (let i = 0; i < 25; i++) { let n = {}; n.a = o; n.b = o; o = n; } return o.a.x;"#,
        ),
        (
            "set_add_growth",
            r#"const s = new Set(); const big = "x".repeat(300000); for (let i = 0; i < 10; i++) s.add(big + i); return s.size;"#,
        ),
        (
            "string_split_empty_oom",
            r#"const s = "a".repeat(40000); return s.split("").length;"#,
        ),
        (
            "string_split_regex_groups_oom",
            r#"const s = "a".repeat(20000); return s.split(/(a)(a)?(a)?/).length;"#,
        ),
        (
            "string_match_global_oom",
            r#"const s = "a".repeat(40000); return s.match(/a/g).length;"#,
        ),
        (
            "string_match_groups_oom",
            r#"const s = "a".repeat(200000); return s.match(/((((((((((.*))))))))))/).length;"#,
        ),
        (
            "string_to_upper_unicode_expansion",
            r#"const s = "ΐ".repeat(400000); return s.toUpperCase().length;"#,
        ),
        (
            "string_to_lower_unicode_expansion",
            r#"const s = "İ".repeat(400000); return s.toLowerCase().length;"#,
        ),
    ] {
        let res = execute_ptc_program(code, &W3aBridge);
        assert_eq!(res.status, "error", "expected RangeError for {label}");
        assert!(
            res.error.as_deref().unwrap_or("").contains("RangeError"),
            "{label}: {:?}",
            res.error
        );
    }

    // Verify Set delete/clear reclaim budget and normal Unicode case conversion works.
    let ok = execute_ptc_program(
        r#"
        const s = new Set();
        const big = "x".repeat(400000);
        s.add(big + "1");
        s.add(big + "2");
        s.add(big + "2");
        s.delete(big + "1");
        s.add(big + "3");
        const sz = s.size;
        s.clear();
        s.add(big + "4");
        return [sz, s.size, "héllo".toUpperCase(), "HÉLLO".toLowerCase()];
        "#,
        &W3aBridge,
    );
    assert_eq!(ok.status, "ok", "{:?}", ok.error);
    assert_eq!(ok.value, json!([2, 1, "HÉLLO", "héllo"]));
}

#[test]
fn regex_cache_is_bounded_on_distinct_patterns() {
    let mut vm = Vm::new(&W3aBridge);
    for i in 0..200 {
        let pat = format!("pattern_{i}+");
        assert!(vm.compile_regex(&pat, "").is_ok());
    }
    assert!(
        vm.regex_cache.len() <= PTC_MAX_CALL_DEPTH,
        "regex_cache.len()={} exceeded {}",
        vm.regex_cache.len(),
        PTC_MAX_CALL_DEPTH
    );
    assert!(
        vm.regex_cache_bytes <= PTC_MAX_RESULT_BYTES,
        "regex_cache_bytes={} exceeded {}",
        vm.regex_cache_bytes,
        PTC_MAX_RESULT_BYTES
    );
}

#[test]
fn recursive_functions_and_lexical_closures_and_in_place_mutations_work() {
    let res = execute_ptc_program(
        r#"
        // 1. Recursive function declaration
        function fact(n) {
            return n <= 1 ? 1 : n * fact(n - 1);
        }

        // 2. Mutually recursive function declarations
        function isEven(n) { return n === 0 ? true : isOdd(n - 1); }
        function isOdd(n) { return n === 0 ? false : isEven(n - 1); }

        // 3. Named function expression (private recursive binding)
        const fibFn = function fib(n) {
            return n <= 1 ? n : fib(n - 1) + fib(n - 2);
        };
        const fibLeaked = typeof fib;

        // 4. Recursive arrow function
        const sumTo = n => n <= 0 ? 0 : n + sumTo(n - 1);

        // 5. Outer variable, array, and object mutations inside forEach/map/filter/closures
        let total = 0;
        const doubled = [];
        const freq = {};
        [1, 2, 3, 4].forEach(x => {
            total += x;
            doubled.push(x * 2);
            const k = x % 2 === 0 ? "even" : "odd";
            freq[k] = (freq[k] || 0) + 1;
        });

        let filterCalls = 0;
        const evens = [1, 2, 3, 4].filter(x => { filterCalls++; return x % 2 === 0; });

        let mapSum = 0;
        const mapped = [10, 20].map(x => { mapSum += x; return x + 1; });

        // 6. Stateful closure counter
        function makeCounter(start) {
            let cur = start;
            return () => ++cur;
        }
        const inc = makeCounter(10);
        const counts = [inc(), inc(), inc()];

        // 7. In-place Object.assign and reference equality (including self-assign)
        const target = { a: 1 };
        const ret = Object.assign(target, { b: 2 }, { c: 3 });
        const sameRef = ret === target;
        Object.assign(target, target);

        // 8. Chained closures in loop without exponential memory blowup
        let f = () => 7;
        for (let i = 0; i < 25; i++) {
            let g = f;
            f = () => g();
        }
        const chained = f();

        return {
            fact10: fact(10),
            even8: isEven(8),
            odd7: isOdd(7),
            fib8: fibFn(8),
            fibLeaked,
            sum10: sumTo(10),
            total,
            doubled,
            freq,
            filterCalls,
            evens,
            mapSum,
            mapped,
            counts,
            target,
            sameRef,
            chained,
        };
        "#,
        &W3aBridge,
    );
    assert_eq!(res.status, "ok", "{:?}", res.error);
    assert_eq!(res.value["fact10"], json!(3_628_800));
    assert_eq!(res.value["even8"], json!(true));
    assert_eq!(res.value["odd7"], json!(true));
    assert_eq!(res.value["fib8"], json!(21));
    assert_eq!(res.value["fibLeaked"], json!("undefined"));
    assert_eq!(res.value["sum10"], json!(55));
    assert_eq!(res.value["total"], json!(10));
    assert_eq!(res.value["doubled"], json!([2, 4, 6, 8]));
    assert_eq!(res.value["freq"], json!({"even": 2, "odd": 2}));
    assert_eq!(res.value["filterCalls"], json!(4));
    assert_eq!(res.value["evens"], json!([2, 4]));
    assert_eq!(res.value["mapSum"], json!(30));
    assert_eq!(res.value["mapped"], json!([11, 21]));
    assert_eq!(res.value["counts"], json!([11, 12, 13]));
    assert_eq!(res.value["target"], json!({"a": 1, "b": 2, "c": 3}));
    assert_eq!(res.value["sameRef"], json!(true));
    assert_eq!(res.value["chained"], json!(7));
}

#[test]
fn to_serde_preserves_two_pow_63_without_i64_truncation() {
    let res = execute_ptc_program(
        r#"return { pow63: 2 ** 63, negPow63: -(2 ** 63), safeInt: 9007199254740991 };"#,
        &W3aBridge,
    );
    assert_eq!(res.status, "ok", "{:?}", res.error);
    assert_eq!(
        res.value["pow63"].as_i64(),
        None,
        "2^63 must not truncate to i64::MAX: {:?}",
        res.value["pow63"]
    );
    assert_eq!(
        res.value["pow63"].as_f64(),
        Some(9_223_372_036_854_775_808.0)
    );
    assert_eq!(res.value["negPow63"].as_i64(), Some(i64::MIN));
    assert_eq!(res.value["safeInt"].as_i64(), Some(9_007_199_254_740_991));
}

#[test]
fn bigint_vs_number_comparisons_and_loose_eq_are_exact() {
    let res = execute_ptc_program(
        r#"
        const max128 = BigInt("170141183460469231731687303715884105727");
        const min128 = BigInt("-170141183460469231731687303715884105728");
        return {
            gt53: 9007199254740993n > 9007199254740992,
            lt53Rev: 9007199254740992 < 9007199254740993n,
            eq53Diff: 9007199254740993n == 9007199254740992,
            eq53Same: 9007199254740992n == 9007199254740992,
            fracPosLt: 3n < 3.5,
            fracPosGt: 3n > 2.5,
            fracNegGt: -3n > -3.5,
            fracNegLt: -3n < -2.5,
            zeroNegFrac: 0n > -0.5,
            zeroPosFrac: 0n < 0.5,
            zeroNegZeroEq: 0n == -0.0,
            maxEqHuge: max128 == 1e40,
            maxLtHuge: max128 < 1e40,
            minEqNegHuge: min128 == -1e40,
            minGtNegHuge: min128 > -1e40,
            nanLt: 1n < NaN,
            nanGt: 1n > NaN,
            nanEq: 1n == NaN,
            infLt: max128 < Infinity,
            negInfGt: min128 > -Infinity,
        };
        "#,
        &W3aBridge,
    );
    assert_eq!(res.status, "ok", "{:?}", res.error);
    assert_eq!(res.value["gt53"], json!(true));
    assert_eq!(res.value["lt53Rev"], json!(true));
    assert_eq!(res.value["eq53Diff"], json!(false));
    assert_eq!(res.value["eq53Same"], json!(true));
    assert_eq!(res.value["fracPosLt"], json!(true));
    assert_eq!(res.value["fracPosGt"], json!(true));
    assert_eq!(res.value["fracNegGt"], json!(true));
    assert_eq!(res.value["fracNegLt"], json!(true));
    assert_eq!(res.value["zeroNegFrac"], json!(true));
    assert_eq!(res.value["zeroPosFrac"], json!(true));
    assert_eq!(res.value["zeroNegZeroEq"], json!(true));
    assert_eq!(res.value["maxEqHuge"], json!(false));
    assert_eq!(res.value["maxLtHuge"], json!(true));
    assert_eq!(res.value["minEqNegHuge"], json!(false));
    assert_eq!(res.value["minGtNegHuge"], json!(true));
    assert_eq!(res.value["nanLt"], json!(false));
    assert_eq!(res.value["nanGt"], json!(false));
    assert_eq!(res.value["nanEq"], json!(false));
    assert_eq!(res.value["infLt"], json!(true));
    assert_eq!(res.value["negInfGt"], json!(true));
}

#[test]
fn ecma_262_regex_replacement_substitutions_and_regex_value_isolation() {
    let res = execute_ptc_program(
        r#"
        const plainObj = { __regex_pattern: "a", __regex_flags: "g" };
        return {
            wholeMatch: "foo123bar".replace(/\d+/, "[$&]"),
            prePost: "pre-MID-post".replace(/MID/, "<$`|$&|$'>"),
            escapedDollar: "abc".replace(/b/, "$$&"),
            dollarZeroLiteral: "abc".replace(/(a)/, "$0-$1"),
            twoDigitFallback: "ab".replace(/(a)/, "$12-$01-$2"),
            optionalGroup: "a".replace(/(a)(b)?/, "$1[$2]"),
            namedGroup: "2026-12".replace(/(?<y>\d{4})-(?<m>\d{2})/, "$<m>/$<y>"),
            namedLiteralNoNamed: "ab".replace(/(a)/, "$<x>"),
            reProps: [/foo/gi.source, /foo/gi.flags, /foo/gi.global, /foo/gi.ignoreCase, String(/ab/m)],
            spoofNotRegex: "aaa".replace(plainObj, "x"),
        };
        "#,
        &W3aBridge,
    );
    assert_eq!(res.status, "ok", "{:?}", res.error);
    assert_eq!(res.value["wholeMatch"], json!("foo[123]bar"));
    assert_eq!(res.value["prePost"], json!("pre-<pre-|MID|-post>-post"));
    assert_eq!(res.value["escapedDollar"], json!("a$&c"));
    assert_eq!(res.value["dollarZeroLiteral"], json!("$0-abc"));
    assert_eq!(res.value["twoDigitFallback"], json!("a2-a-$2b"));
    assert_eq!(res.value["optionalGroup"], json!("a[]"));
    assert_eq!(res.value["namedGroup"], json!("12/2026"));
    assert_eq!(res.value["namedLiteralNoNamed"], json!("$<x>b"));
    assert_eq!(
        res.value["reProps"],
        json!(["foo", "gi", true, true, "/ab/m"])
    );
    assert_eq!(res.value["spoofNotRegex"], json!("aaa"));
}

#[test]
fn promise_all_rejects_before_advancing_budget_and_unwraps_nested_pending_calls() {
    // 1. Rejected sibling in Promise.all must NOT advance child_calls_count or stage stats.
    let rej = execute_ptc_program(
        r#"
        let caught = null;
        try {
            await Promise.all([
                tools.invoke("echo_num", { n: 1 }),
                tools.invoke("echo_num", { n: 2 }),
                Promise.reject("early_boom"),
            ]);
        } catch (e) {
            caught = e;
        }
        const ok = await tools.invoke("echo_num", { n: 5 });
        return { caught, v: ok.v };
        "#,
        &W3aBridge,
    );
    assert_eq!(rej.status, "ok", "{:?}", rej.error);
    assert_eq!(rej.value, json!({"caught": "early_boom", "v": 50}));
    assert_eq!(rej.stats.tool_calls, 1);
    assert_eq!(rej.stats.call_stages, 1);
    assert_eq!(rej.stats.parallel_stages, 0);

    // 2. Nested PendingCall inside Promise.resolve(...) must be unwrapped and run in parallel.
    let nested = execute_ptc_program(
        r#"
        const [a, b, c] = await Promise.all([
            tools.invoke("echo_num", { n: 2 }),
            Promise.resolve(tools.invoke("echo_num", { n: 3 })),
            Promise.resolve(Promise.resolve(tools.invoke("echo_num", { n: 4 }))),
        ]);
        return [a.v, b.v, c.v];
        "#,
        &W3aBridge,
    );
    assert_eq!(nested.status, "ok", "{:?}", nested.error);
    assert_eq!(nested.value, json!([20, 30, 40]));
    assert_eq!(nested.stats.tool_calls, 3);
    assert_eq!(nested.stats.call_stages, 1);
    assert_eq!(nested.stats.parallel_stages, 1);

    // 3. Nested mutating PendingCall inside Promise.resolve(...) must disable parallel batching.
    let mixed = execute_ptc_program(
        r#"
        const [a, b] = await Promise.all([
            tools.invoke("echo_num", { n: 1 }),
            Promise.resolve(tools.invoke("mutate_thing", { id: 9 })),
        ]);
        return [a.v, b.mutated];
        "#,
        &W3aBridge,
    );
    assert_eq!(mixed.status, "ok", "{:?}", mixed.error);
    assert_eq!(mixed.value, json!([10, 9]));
    assert_eq!(mixed.stats.tool_calls, 2);
    assert_eq!(mixed.stats.parallel_stages, 0);
}

#[test]
fn vm_tick_aborts_immediately_on_host_cancellation_even_inside_try_catch() {
    struct CancelAfterBridge {
        probes: AtomicUsize,
        cancel_after: usize,
        always_cancelled: AtomicBool,
    }

    impl PtcHostBridge for CancelAfterBridge {
        fn is_read_only(&self, _tool_name: &str) -> bool {
            true
        }

        fn invoke_tool(
            &self,
            tool_name: &str,
            _args: &Value,
            call_index: usize,
        ) -> PtcChildOutcome {
            PtcChildOutcome {
                call_id: format!("c{call_index}"),
                name: tool_name.into(),
                output: "{}".into(),
                is_error: false,
                read_only: true,
            }
        }

        fn search_catalog(&self, _args: &Value) -> Value {
            json!({"items": []})
        }

        fn is_cancelled(&self) -> bool {
            if self.always_cancelled.load(Ordering::SeqCst) {
                return true;
            }
            self.probes.fetch_add(1, Ordering::SeqCst) >= self.cancel_after
        }
    }

    let pre_cancelled = CancelAfterBridge {
        probes: AtomicUsize::new(0),
        cancel_after: 0,
        always_cancelled: AtomicBool::new(true),
    };
    let r0 = execute_ptc_program("return 42;", &pre_cancelled);
    assert_eq!(r0.status, "error");
    assert!(
        r0.error.as_deref().unwrap_or("").contains("Cancelled"),
        "{:?}",
        r0.error
    );
    assert_eq!(r0.stats.steps, 0);

    let mid_cancel = CancelAfterBridge {
        probes: AtomicUsize::new(0),
        cancel_after: 25,
        always_cancelled: AtomicBool::new(false),
    };
    let r1 = execute_ptc_program(
        r#"
        try {
            let i = 0;
            while (true) { i++; }
        } catch (e) {
            return "swallowed";
        } finally {
            let x = 1;
        }
        return "unreachable";
        "#,
        &mid_cancel,
    );
    assert_eq!(r1.status, "error");
    assert!(
        r1.error.as_deref().unwrap_or("").contains("Cancelled"),
        "{:?}",
        r1.error
    );
    assert!(
        r1.stats.steps < 100,
        "expected early cancellation, ran {} steps",
        r1.stats.steps
    );
}
