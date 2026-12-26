//! Hand-authored OpenAPI component registry. This is the single source for
//! `contracts/api_v1.yaml` `components`; `contracts/api_v1_paths/` holds only paths
//! and operation documents. `tofu-xtask contracts` renders the full YAML.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ComponentCategory {
    Schema,
    Response,
    Parameter,
    SecurityScheme,
}

impl ComponentCategory {
    pub const fn key(self) -> &'static str {
        match self {
            Self::Schema => "schemas",
            Self::Response => "responses",
            Self::Parameter => "parameters",
            Self::SecurityScheme => "securitySchemes",
        }
    }
}

pub struct OpenApiComponent {
    pub category: ComponentCategory,
    pub name: &'static str,
    pub json: &'static str,
}

pub static COMPONENTS: &[OpenApiComponent] = &[
    OpenApiComponent {
        category: ComponentCategory::SecurityScheme,
        name: "bearerAuth",
        json: r####"{"type":"http","scheme":"bearer","bearerFormat":"tofu_live_<32hex> | tofu_admin_<32hex>","description":"API key bearer token. Issued via `POST /api/v4/keys` (admin scope) or the Settings UI."}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingCash",
        json: r####"{"type":"object","additionalProperties":false,"required":["cash","version"],"properties":{"cash":{"type":"number"},"version":{"type":"string","pattern":"^(0|[1-9][0-9]*)$"}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingCashUpdate",
        json: r####"{"type":"object","additionalProperties":false,"required":["amount"],"properties":{"amount":{"oneOf":[{"type":"number"},{"type":"string","description":"Finite decimal amount."}]},"expected_version":{"type":"string","pattern":"^(0|[1-9][0-9]*)$"}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingTransaction",
        json: r####"{"type":"object","additionalProperties":false,"required":["id","symbol","asset_name","type","shares","price","amount","note","tx_date","created_at"],"properties":{"id":{"type":"string","pattern":"^[1-9][0-9]*$"},"symbol":{"type":"string"},"asset_name":{"type":"string"},"type":{"type":"string"},"shares":{"type":"number"},"price":{"type":"number"},"amount":{"type":"number"},"note":{"type":"string"},"tx_date":{"type":"string"},"created_at":{"type":"integer","format":"int64"}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingPortfolio",
        json: r####"{"type":"object","additionalProperties":false,"required":["holdings","available_cash","cash_version"],"properties":{"holdings":{"type":"array","items":{"$ref":"#/components/schemas/TradingHolding"}},"available_cash":{"type":"number"},"cash_version":{"type":"string","pattern":"^(0|[1-9][0-9]*)$"}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingHoldingCreate",
        json: r####"{"type":"object","additionalProperties":false,"required":["symbol"],"properties":{"symbol":{"type":"string","minLength":1},"asset_name":{"type":"string"},"shares":{"type":"number","minimum":0},"buy_price":{"type":"number","minimum":0},"buy_date":{"type":"string"},"note":{"type":"string"}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingHoldingClearRequest",
        json: r####"{"type":"object","additionalProperties":false,"required":["holdings"],"properties":{"holdings":{"type":"array","items":{"$ref":"#/components/schemas/TradingHoldingClearSelection"}}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingHoldingClearSelection",
        json: r####"{"type":"object","additionalProperties":false,"required":["holding_id","expected_version"],"properties":{"holding_id":{"type":"string","pattern":"^[1-9][0-9]*$"},"expected_version":{"type":"string","pattern":"^[1-9][0-9]*$"}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingHoldingClearResult",
        json: r####"{"type":"object","additionalProperties":false,"required":["deleted","conflicts"],"properties":{"deleted":{"type":"integer","format":"int64","minimum":0},"conflicts":{"type":"array","items":{"$ref":"#/components/schemas/TradingHoldingClearConflict"}}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingHoldingClearConflict",
        json: r####"{"type":"object","additionalProperties":false,"required":["holding_id","reason"],"properties":{"holding_id":{"type":"string","pattern":"^[1-9][0-9]*$"},"reason":{"type":"string","enum":["missing","version_changed"]}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingHoldingEdit",
        json: r####"{"type":"object","additionalProperties":false,"properties":{"shares":{"type":"number","minimum":0},"buy_price":{"type":"number","minimum":0},"buy_date":{"type":"string"},"note":{"type":"string"},"expected_version":{"type":"string","pattern":"^[1-9][0-9]*$"}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingStrategyArchive",
        json: r####"{"type":"object","additionalProperties":false,"required":["strategies","performance","aggregate","type_labels"],"properties":{"strategies":{"type":"array","items":{"$ref":"#/components/schemas/TradingStrategyRecord"}},"performance":{"type":"object","additionalProperties":{"$ref":"#/components/schemas/TradingStrategyPerformance"}},"aggregate":{"$ref":"#/components/schemas/TradingStrategyAggregate"},"type_labels":{"type":"object","additionalProperties":{"type":"string"}}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingStrategyRecord",
        json: r####"{"type":"object","additionalProperties":false,"required":["id","name","type","logic","scenario","status","source","created_at"],"properties":{"id":{"type":"string","pattern":"^[1-9][0-9]*$"},"name":{"type":"string"},"type":{"type":"string"},"logic":{"type":"string"},"scenario":{"type":"string"},"status":{"type":"string"},"source":{"type":"string"},"created_at":{"type":"string"}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingStrategyObservation",
        json: r####"{"type":"object","additionalProperties":false,"required":["return_pct","source","date"],"properties":{"return_pct":{"type":["number","null"]},"source":{"type":"string"},"date":{"type":"string"}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingStrategyPerformance",
        json: r####"{"type":"object","additionalProperties":false,"required":["win_rate","avg_return","best_return","worst_return","total_uses","recent"],"properties":{"win_rate":{"type":["number","null"]},"avg_return":{"type":["number","null"]},"best_return":{"type":["number","null"]},"worst_return":{"type":["number","null"]},"total_uses":{"type":"integer","format":"int64","minimum":0},"recent":{"type":"array","items":{"$ref":"#/components/schemas/TradingStrategyObservation"}}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingStrategyAggregate",
        json: r####"{"type":"object","additionalProperties":false,"required":["total_strategies","active_count","with_performance_data","avg_win_rate"],"properties":{"total_strategies":{"type":"integer","format":"int64","minimum":0},"active_count":{"type":"integer","format":"int64","minimum":0},"with_performance_data":{"type":"integer","format":"int64","minimum":0},"avg_win_rate":{"type":["number","null"]}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingReplayBenchmark",
        json: r####"{"type":"object","additionalProperties":false,"required":["run_id","index_id","index_name","source","benchmark_return_pct","replay_return_pct","alpha_pct","curve"],"properties":{"run_id":{"type":"string","format":"uuid"},"index_id":{"type":"string"},"index_name":{"type":"string"},"source":{"type":"string","enum":["retained_archive"]},"benchmark_return_pct":{"type":["number","null"]},"replay_return_pct":{"type":["number","null"]},"alpha_pct":{"type":["number","null"]},"curve":{"type":"array","items":{"$ref":"#/components/schemas/TradingReplayBenchmarkDay"}}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingReplayBenchmarkDay",
        json: r####"{"type":"object","additionalProperties":false,"required":["date","equity","index_close","index_equity"],"properties":{"date":{"type":"string","format":"date"},"equity":{"type":"number"},"index_close":{"type":"number","exclusiveMinimum":0},"index_equity":{"type":["number","null"]}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingCoverageReport",
        json: r####"{"type":"object","additionalProperties":false,"required":["source","date_range","prices","indices","macro","intel"],"properties":{"source":{"type":"string","enum":["retained_archive"]},"date_range":{"$ref":"#/components/schemas/TradingCoverageDates"},"prices":{"type":"object","additionalProperties":{"$ref":"#/components/schemas/TradingCoveragePrice"}},"indices":{"type":"object","additionalProperties":{"$ref":"#/components/schemas/TradingCoverageCount"}},"macro":{"type":"object","additionalProperties":{"$ref":"#/components/schemas/TradingCoverageCount"}},"intel":{"$ref":"#/components/schemas/TradingCoverageIntel"}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingCoverageDates",
        json: r####"{"type":"object","additionalProperties":false,"required":["start","end"],"properties":{"start":{"type":"string","format":"date"},"end":{"type":"string","format":"date"}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingCoveragePrice",
        json: r####"{"type":"object","additionalProperties":false,"required":["count","first","last"],"properties":{"count":{"type":"integer","minimum":0,"format":"int64"},"first":{"type":["string","null"],"format":"date"},"last":{"type":["string","null"],"format":"date"}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingCoverageCount",
        json: r####"{"type":"object","additionalProperties":false,"required":["count"],"properties":{"count":{"type":"integer","minimum":0,"format":"int64"}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingCoverageIntel",
        json: r####"{"type":"object","additionalProperties":false,"required":["total_items","dates_covered","total_days","coverage_pct","avg_items_per_day"],"properties":{"total_items":{"type":"integer","minimum":0,"format":"int64"},"dates_covered":{"type":"integer","minimum":0,"format":"int64"},"total_days":{"type":"integer","minimum":1,"format":"int64"},"coverage_pct":{"type":"number","minimum":0,"maximum":100},"avg_items_per_day":{"type":"number","minimum":0}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingSimIdentity",
        json: r####"{"type":"object","additionalProperties":false,"required":["session_id","status","start_date","end_date","initial_capital"],"properties":{"session_id":{"type":"string","minLength":1},"status":{"type":"string"},"start_date":{"type":"string"},"end_date":{"type":"string"},"initial_capital":{"type":"number"}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingSimSummary",
        json: r####"{"type":"object","additionalProperties":false,"required":["session","created_at","strategy","config","metrics","benchmark"],"properties":{"session":{"$ref":"#/components/schemas/TradingSimIdentity"},"created_at":{"type":"string"},"strategy":{"type":"string"},"config":{"type":"object","additionalProperties":true},"metrics":{"type":"object","additionalProperties":true},"benchmark":{"type":"object","additionalProperties":true}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingSimSessions",
        json: r####"{"type":"object","additionalProperties":false,"required":["sessions"],"properties":{"sessions":{"type":"array","items":{"$ref":"#/components/schemas/TradingSimSummary"}}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingSimStats",
        json: r####"{"type":"object","additionalProperties":false,"required":["session","metrics","benchmark","trade_count","total_trades","winning_trades","total_pnl","total_fees"],"properties":{"session":{"$ref":"#/components/schemas/TradingSimIdentity"},"metrics":{"type":"object","additionalProperties":true},"benchmark":{"type":"object","additionalProperties":true},"trade_count":{"type":"integer","minimum":0,"format":"int64"},"total_trades":{"type":"integer","minimum":0,"format":"int64"},"winning_trades":{"type":"integer","minimum":0,"format":"int64"},"total_pnl":{"type":"number"},"total_fees":{"type":"number"}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingSimJournalEntry",
        json: r####"{"type":"object","additionalProperties":false,"required":["id","session_id","sim_date","entry_type","action","symbol","amount","reasoning","signals","confidence","created_at"],"properties":{"id":{"type":"string","pattern":"^[1-9][0-9]*$"},"session_id":{"type":"string","minLength":1},"sim_date":{"type":"string"},"entry_type":{"type":"string"},"action":{"type":"string"},"symbol":{"type":"string"},"amount":{"type":"number"},"reasoning":{"type":"string"},"signals":{"type":"object","additionalProperties":true},"confidence":{"type":"integer","format":"int64"},"created_at":{"type":"string"}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingSimJournal",
        json: r####"{"type":"object","additionalProperties":false,"required":["journal"],"properties":{"journal":{"type":"array","items":{"$ref":"#/components/schemas/TradingSimJournalEntry"}}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingAssetMarket",
        json: r####"{"type":"string","enum":["SH","SZ","fund"]}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingAssetMatch",
        json: r####"{"type":"object","additionalProperties":false,"required":["code","name","type","market"],"properties":{"code":{"type":"string"},"name":{"type":"string"},"type":{"type":"string"},"market":{"$ref":"#/components/schemas/TradingAssetMarket"}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingAssetSearch",
        json: r####"{"type":"object","additionalProperties":false,"required":["results","unavailable_sources"],"properties":{"results":{"type":"array","items":{"$ref":"#/components/schemas/TradingAssetMatch"}},"unavailable_sources":{"type":"array","items":{"type":"string","enum":["listed","funds"]}}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingMarketHistory",
        json: r####"{"type":"object","additionalProperties":false,"required":["code","source","history"],"properties":{"code":{"type":"string","minLength":1},"source":{"type":"string","enum":["retained_archive"]},"history":{"type":"array","items":{"$ref":"#/components/schemas/TradingMarketObservation"}}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingProviderMarketHistory",
        json: r####"{"type":"object","additionalProperties":false,"required":["code","market","source","price_basis","history"],"properties":{"code":{"type":"string","pattern":"^[0-9]{6}$"},"market":{"$ref":"#/components/schemas/TradingAssetMarket"},"source":{"type":"string","enum":["eastmoney"]},"price_basis":{"type":"string","enum":["unadjusted_close","published_nav"]},"history":{"type":"array","items":{"$ref":"#/components/schemas/TradingMarketObservation"}}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingMarketObservation",
        json: r####"{"type":"object","additionalProperties":false,"required":["date","nav","open","acc_nav","change_pct"],"properties":{"date":{"type":"string","format":"date"},"nav":{"type":["number","null"]},"open":{"type":["number","null"]},"acc_nav":{"type":["number","null"]},"change_pct":{"type":["number","null"]}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingActiveReplayJob",
        json: r####"{"type":"object","additionalProperties":false,"required":["run_id","status","created_at_ms"],"properties":{"run_id":{"type":"string","format":"uuid"},"status":{"type":"string","enum":["queued","running"]},"created_at_ms":{"type":"integer","format":"int64","minimum":0}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingReplayJob",
        json: r####"{"type":"object","additionalProperties":false,"required":["run_id","status","cancel_requested"],"properties":{"run_id":{"type":"string","format":"uuid"},"status":{"type":"string","enum":["queued","running","complete","failed","cancelled"]},"cancel_requested":{"type":"boolean"},"report_available":{"type":"boolean","description":"A terminal replay record exists for this cancelled job. Returned when inspecting a cancelled job."}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingReplayScenario",
        json: r####"{"type":"object","additionalProperties":false,"required":["run_id","config"],"oneOf":[{"required":["bars"],"properties":{"bars":{"type":"array"}}},{"required":["archive_symbols"],"properties":{"archive_symbols":{"type":"array"}}},{"required":["provider_assets"],"properties":{"provider_assets":{"type":"array"}}},{"required":["price_snapshot_id"],"properties":{"price_snapshot_id":{"type":"string"}}}],"properties":{"run_id":{"type":"string","format":"uuid"},"config":{"$ref":"#/components/schemas/TradingReplayConfiguration"},"bars":{"type":["array","null"],"items":{"$ref":"#/components/schemas/TradingReplayBar"}},"archive_symbols":{"type":["array","null"],"items":{"type":"string","minLength":1}},"provider_assets":{"type":["array","null"],"minItems":1,"uniqueItems":true,"description":"Listed securities whose unadjusted open and close are fetched and frozen by the server. Decisions and fees use the qualified symbol MARKET.CODE.","items":{"$ref":"#/components/schemas/TradingReplayProviderAsset"}},"price_snapshot_id":{"type":["string","null"],"format":"uuid","description":"An acquired owner snapshot whose date range exactly matches this scenario. Decisions and fees use the qualified symbol MARKET.CODE."},"decisions":{"type":"object","description":"Explicit decisions indexed by the ISO calendar date of a decision step.","additionalProperties":{"type":"array","items":{"$ref":"#/components/schemas/TradingReplayDecision"}}},"zero_cost":{"type":"boolean","default":false},"fee_schedules":{"type":"array","items":{"type":"object"},"description":"Frozen per-symbol fee schedules in the native replay scenario format."}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingReplayProviderAsset",
        json: r####"{"type":"object","additionalProperties":false,"required":["market","code"],"properties":{"market":{"type":"string","enum":["SH","SZ"]},"code":{"type":"string","pattern":"^[0-9]{6}$"}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingPriceSnapshotRequest",
        json: r####"{"type":"object","additionalProperties":false,"required":["snapshot_id","start_date","end_date","assets"],"properties":{"snapshot_id":{"type":"string","format":"uuid"},"start_date":{"type":"string","format":"date"},"end_date":{"type":"string","format":"date"},"assets":{"type":"array","minItems":1,"uniqueItems":true,"items":{"$ref":"#/components/schemas/TradingReplayProviderAsset"}}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingPriceSnapshotProgress",
        json: r####"{"type":"object","additionalProperties":false,"required":["snapshot_id","status","start_date","end_date","assets"],"properties":{"snapshot_id":{"type":"string","format":"uuid"},"status":{"type":"string","enum":["pending","ready"]},"start_date":{"type":"string","format":"date"},"end_date":{"type":"string","format":"date"},"assets":{"type":"array","items":{"$ref":"#/components/schemas/TradingPriceSnapshotAssetProgress"}}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingPriceSnapshotAssetProgress",
        json: r####"{"type":"object","additionalProperties":false,"required":["symbol","bar_count"],"properties":{"symbol":{"type":"string","pattern":"^(SH|SZ)\\.[0-9]{6}$"},"bar_count":{"type":["integer","null"],"minimum":1,"description":"Null until validated prices have been committed for this symbol."}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingPriceSnapshotEnvelope",
        json: r####"{"type":"object","additionalProperties":false,"required":["data","meta"],"properties":{"data":{"$ref":"#/components/schemas/TradingPriceSnapshotProgress"},"meta":{"$ref":"#/components/schemas/ResponseMeta"}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingReplayConfiguration",
        json: r####"{"type":"object","additionalProperties":false,"required":["start_date","end_date","initial_capital","max_positions","max_position_pct","min_confidence","step_days","risk"],"properties":{"start_date":{"type":"string","format":"date"},"end_date":{"type":"string","format":"date"},"initial_capital":{"type":"number","minimum":0},"max_positions":{"type":"integer","minimum":0},"max_position_pct":{"type":"number","minimum":0,"maximum":100},"min_confidence":{"type":"number","minimum":0,"maximum":100},"step_days":{"type":"integer","minimum":1},"risk":{"type":"object","required":["mode"],"description":"A fixed or adaptive risk policy in the native replay scenario format.","properties":{"mode":{"type":"string","enum":["fixed","adaptive"]}}}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingReplayBar",
        json: r####"{"type":"object","additionalProperties":false,"required":["symbol","date"],"properties":{"symbol":{"type":"string","minLength":1},"date":{"type":"string","format":"date"},"open":{"type":"number","nullable":true},"close":{"type":"number","nullable":true}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingReplayDecision",
        json: r####"{"type":"object","additionalProperties":false,"required":["symbol","intent","confidence","reason"],"properties":{"symbol":{"type":"string","minLength":1},"confidence":{"type":"number"},"reason":{"type":"string"},"intent":{"type":"object","required":["action"],"properties":{"action":{"type":"string","enum":["buy","sell"]},"amount":{"type":"number"}}}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TradingHolding",
        json: r####"{"type":"object","additionalProperties":false,"required":["id","version","symbol","asset_name","shares","buy_price","buy_date","note"],"properties":{"id":{"type":"string","pattern":"^[1-9][0-9]*$"},"version":{"type":"string","pattern":"^[1-9][0-9]*$"},"symbol":{"type":"string","minLength":1},"asset_name":{"type":"string"},"shares":{"type":"number"},"buy_price":{"type":"number"},"buy_date":{"type":"string"},"note":{"type":"string"}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TypedErrorEnvelope",
        json: r####"{"type":"object","properties":{"kind":{"type":"string","enum":["abnormal_stop","aborted","bad_request","budget_exceeded","content_filter","content_refused","context_compaction","delivery_unknown","dispatch_authority_lost","dispatch_exhausted","dispatch_grant_revoked","endpoint_unreachable","event_delivery_failed","execution_token_usage_unknown","generic","internal","invalid_image","model_limit","network","no_slot","not_found","oauth_reauth","permission","premature_close","prompt_too_long","quota","ratelimit","server_busy","server_offline","storage_fence","storage_unavailable","stream_only","task_start_failed","timeout","tool_call_rejected","tool_loop","tool_not_available","tool_rounds_exhausted","tool_timeout","upstream_error","worker_lost"]},"severity":{"type":"string","enum":["warning","error"]},"message":{"type":"string"},"hint":{"type":"string"},"detail":{"type":"string"},"model":{"type":"string"},"context":{"type":"string"},"source":{"type":"string"},"raw":{"type":"string"},"titleKey":{"type":"string"},"hintKey":{"type":"string"},"retryable":{"type":"boolean"},"failureStage":{"type":"string"},"transportReason":{"type":"string"},"transportCause":{"type":"string"},"requestBytes":{"type":"integer","minimum":0},"timeoutSeconds":{"type":"number","minimum":0},"origin":{"type":"string","enum":["local"]},"providerReached":{"type":"boolean"},"reason":{"type":"string"},"billingStop":{"type":"object","properties":{"providerId":{"type":"string"},"credentialId":{"type":"string"},"deploymentId":{"type":"string"},"model":{"type":"string"},"keyTail":{"type":"string","maxLength":4},"statusCode":{"type":"integer"},"scope":{"type":"string","enum":["key","model"]},"observedAtMs":{"type":"integer","minimum":0}},"additionalProperties":false},"toolSchemaTokens":{"type":"integer","minimum":0,"maximum":9007199254740991},"promptBudgetTokens":{"type":"integer","minimum":0,"maximum":9007199254740991},"totalTokens":{"type":"integer","minimum":0,"maximum":9007199254740991},"contextWindowTokens":{"type":"integer","minimum":0,"maximum":9007199254740991}},"required":["kind","severity","retryable","message","hint","detail","model","context","source","raw"],"additionalProperties":true}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ErrorEnvelope",
        json: r####"{"type":"object","properties":{"ok":{"type":"boolean","enum":[false]},"error":{"anyOf":[{"type":"string"},{"$ref":"#/components/schemas/TypedErrorEnvelope"},{"type":"object","additionalProperties":true,"description":"Legacy structured error. New endpoints should emit TypedErrorEnvelope."}]},"request_id":{"type":"string"}},"required":["ok","error"]}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ChatMessage",
        json: r####"{"type":"object","required":["role","content"],"properties":{"role":{"type":"string","enum":["system","user","assistant","tool"]},"content":{"oneOf":[{"type":"string"},{"type":"array","items":{"type":"object"}},{"type":"null"}]},"name":{"type":"string"},"tool_calls":{"type":"array","items":{"type":"object"}},"tool_call_id":{"type":"string"}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ChatCompletionBaseRequest",
        json: r####"{"type":"object","required":["messages"],"properties":{"messages":{"type":"array","items":{"$ref":"#/components/schemas/ChatMessage"}},"tools":{"type":"array","items":{"type":"object"}},"tool_choice":{"oneOf":[{"type":"string"},{"type":"object"}]},"temperature":{"type":"number"},"max_tokens":{"type":"integer","minimum":1},"top_p":{"type":"number"},"stream":{"type":"boolean"},"stop":{"oneOf":[{"type":"string"},{"type":"array","items":{"type":"string"}}]},"seed":{"type":"integer"},"response_format":{"type":"object"},"user":{"type":"string"},"config":{"$ref":"#/components/schemas/TofuConfig"},"conversation_id":{"type":"string"},"idempotency_key":{"type":"string"}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "NativeModelSelection",
        json: r####"{"oneOf":[{"type":"object","additionalProperties":false,"required":["creator_id","model_id"],"properties":{"creator_id":{"type":"string","minLength":1},"model_id":{"type":"string","minLength":1}}},{"type":"object","additionalProperties":false,"required":["provider_id","offering_id"],"properties":{"provider_id":{"type":"string","minLength":1},"offering_id":{"type":"string","minLength":1}}}]}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ChatCompletionRequest",
        json: r####"{"allOf":[{"$ref":"#/components/schemas/ChatCompletionBaseRequest"},{"type":"object","required":["model"],"properties":{"model":{"type":"string"}}}]}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "NativeChatCompletionRequest",
        json: r####"{"allOf":[{"$ref":"#/components/schemas/ChatCompletionBaseRequest"},{"type":"object","required":["model"],"properties":{"model":{"$ref":"#/components/schemas/NativeModelSelection"},"routing":{"type":"object"}}}]}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ChatCompletionResponse",
        json: r####"{"type":"object","properties":{"id":{"type":"string"},"object":{"type":"string","enum":["chat.completion"]},"created":{"type":"integer"},"model":{"type":"string"},"provider_id":{"type":"string","maxLength":160,"description":"Final dispatch provider identity; empty when unknown. Earlier attempts may use other routes."},"choices":{"type":"array","items":{"type":"object","properties":{"index":{"type":"integer"},"message":{"$ref":"#/components/schemas/ChatMessage"},"finish_reason":{"type":"string"}}}},"usage":{"type":"object","properties":{"prompt_tokens":{"type":"integer"},"completion_tokens":{"type":"integer"},"total_tokens":{"type":"integer"}}},"task_id":{"type":"string","description":"Tofu-specific. Useful for follow-up polling/abort."}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TofuConfig",
        json: r####"{"type":"object","description":"Typed Tofu agent-run options.  See packages/tofu-contracts/ and packages/tofu-core-rs/ for the canonical field list.  Unknown keys are tolerated and round-trip through the server unchanged.","additionalProperties":true,"properties":{"model":{"type":"string","default":"","description":"Model id (e.g. claude-opus-4-7)."},"preset":{"type":"string","default":"","description":"Preset / effort tier. Frontend now sends model_id directly here."},"maxTokens":{"type":"integer","default":128000,"description":"Max output tokens per call."},"temperature":{"type":"number","default":1.0,"description":"Sampling temperature."},"thinkingEnabled":{"type":"boolean","description":"Enable extended thinking.  None = use model/preset default."},"thinkingDepth":{"type":"string","enum":["","off","low","medium","high","xhigh","max"],"default":"","description":"Thinking-budget tier."},"defaultThinkingDepth":{"type":"string","enum":["off","low","medium","high","xhigh","max"],"default":"medium","description":"User-configured default depth (used when thinking_depth is empty)."},"searchMode":{"type":"string","enum":["off","multi"],"default":"multi","description":"Web-search behaviour. (Legacy \"single\" one-shot mode was retired; a stored \"single\" is silently treated as \"multi\".)"},"fetchEnabled":{"type":"boolean","default":true,"description":"Enable fetch_url tool."},"codeExecEnabled":{"type":"boolean","default":false,"description":"Enable sandboxed code execution."},"memoryEnabled":{"type":"boolean","default":true,"description":"Enable memory tools."},"browserEnabled":{"type":"boolean","default":false,"description":"Enable browser-extension tools."},"desktopEnabled":{"type":"boolean","default":false,"description":"Enable desktop-agent tools."},"imageGenEnabled":{"type":"boolean","default":false,"description":"Enable image-generation tool."},"humanGuidanceEnabled":{"type":"boolean","default":false,"description":"Enable ask_human tool."},"schedulerEnabled":{"type":"boolean","default":false,"description":"Enable scheduler tools."},"mcpEnabled":{"type":"boolean","default":true,"description":"Bridge external MCP servers; their tools are reachable only through search_tools/execute_tools."},"projectPath":{"type":"string","default":"","description":"Primary project directory."},"projectPaths":{"type":"array","items":{},"description":"Multi-root project paths."},"readOnlyPaths":{"type":"array","items":{},"description":"Subset of project paths registered read-only (no writes/edits)."},"tools":{"type":"array","items":{},"description":"Caller-supplied tool list (OpenAI shape).  When non-empty, auto-derived tools are disabled."},"messages":{"type":"array","items":{},"description":"Inline message override.  Normally messages live on the task, not in cfg — set by route adapters."},"toolHistory":{"type":"array","items":{},"description":"Pre-existing tool round history."},"profile":{"type":"string","default":"","description":"Capability profile name (packages/tofu-core-rs/src/engine/). Supplies cfg defaults that explicit keys override. Empty / \"default\" = no-op."},"autopilot":{"type":"boolean","default":false,"description":"Goal mode (virtual-user autonomous loop)."},"disableModelFallback":{"type":"boolean","default":false,"description":"Opt OUT of automatic model fallback for THIS request. The server admin configures a global fallback model (Settings → model defaults); when the primary model errors, the round is silently re-run on that fallback model. Headless callers who pin a model (reproducible runs, benchmarks, evals) usually do NOT want this silent switch — set true to surface the primary error instead (error envelope context=\"fallback-disabled\"). Default false = inherit the server behaviour."},"autoApply":{"type":"boolean","default":true,"description":"Apply edits without prompting."},"contentPrefix":{"type":"string","default":"","description":"Prefix injected before assistant content."},"browserClientId":{"type":"string","default":"","description":"Browser-extension client id."},"excludeLast":{"type":"boolean","default":false,"description":"Exclude last message from context (regen)."},"user":{"type":"string","default":"","description":"OpenAI-compat user identifier (passthrough)."},"checkpointToolRounds":{"type":"array","items":{},"description":"Tool rounds to checkpoint to disk."},"checkpointUsage":{"type":"boolean","default":false,"description":"Persist usage to checkpoint."},"checkpointApiRounds":{"type":"boolean","default":false,"description":"Persist API rounds to checkpoint."},"checkpointModifiedFiles":{"type":"boolean","default":false,"description":"Persist modified-files map."},"checkpointModifiedFileList":{"type":"boolean","default":false,"description":"Persist modified-file list."},"checkpointModifiedFilesTruncated":{"type":"boolean","default":false,"description":"Carry incomplete file-change presentation."}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "TaskState",
        json: r####"{"type":"object","properties":{"id":{"type":"string"},"kind":{"type":"string"},"readSource":{"type":"string","enum":["live","durable"],"description":"Authority used for this state read; durable is a committed owner-scoped row."},"streamState":{"type":"string","description":"Native provider stream termination evidence, retained in committed task results."},"status":{"type":"string","enum":["pending","running","done","error","aborted","interrupted"]},"created_at":{"type":"number"},"finished_at":{"type":"number","nullable":true},"event_replay":{"type":"object","description":"Retained event-window summary. Fetch event bodies from the cursor replay endpoint.","properties":{"retained_count":{"type":"integer"},"base_cursor":{"type":"integer"},"next_cursor":{"type":"integer"}}},"result":{},"result_available":{"type":"boolean","description":"Cold research-action records report whether the original result payload was retained."},"result_digest":{"type":"string","nullable":true,"pattern":"^[0-9a-f]{64}$"},"error":{"oneOf":[{"$ref":"#/components/schemas/TypedErrorEnvelope"},{"type":"null"}]},"meta":{"type":"object","additionalProperties":true}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ApiKey",
        json: r####"{"type":"object","properties":{"id":{"type":"string"},"name":{"type":"string"},"prefix":{"type":"string"},"scopes":{"type":"array","items":{"type":"string"}},"rate_limit_rpm":{"type":"integer"},"rate_limit_tpd":{"type":"integer"},"created_at":{"type":"number"},"last_used_at":{"type":"number","nullable":true},"expires_at":{"type":"number","nullable":true},"disabled":{"type":"boolean"}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ApiSuccessResponse",
        json: r####"{"type":"object","additionalProperties":false,"required":["data","meta"],"properties":{"data":{},"meta":{"$ref":"#/components/schemas/ResponseMeta"}},"description":"Generic projected product JSON success. Data preserves the domain JSON value. Only a true handler transport ok sentinel is removed; an explicit logical-failure ok=false remains inside data. Native domain protocols, raw OpenAPI documents, SSE, downloads and empty responses retain their declared boundaries."}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ApiMeta",
        json: r####"{"type":"object","additionalProperties":false,"required":["apiMajor","schemaVersion","serverBuild","minDesktopBuild","minAndroidBuild"],"properties":{"apiMajor":{"type":"integer","const":4},"schemaVersion":{"type":"integer","minimum":1},"serverBuild":{"type":"string","minLength":1},"minDesktopBuild":{"type":"string","pattern":"^[0-9]+(?:\\.[0-9]+)*$"},"minAndroidBuild":{"type":"integer","minimum":1}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "WorkspaceMoveReviewRoot",
        json: r####"{"type":"object","additionalProperties":false,"required":["node","name","path"],"properties":{"node":{"type":"string"},"name":{"type":"string"},"path":{"type":"string"}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ResourceChangeData",
        json: r####"{"type":"object","required":["id","state","base_revision","preview","can_confirm"],"properties":{"id":{"type":"string"},"state":{"enum":["awaiting_confirmation","applying","applied","revision_changed","needs_reconciliation","colab_offered","colab_failed"]},"base_revision":{"type":"integer"},"revision":{"type":["integer","null"]},"preview":{"type":"object"},"can_confirm":{"type":"boolean"},"workspace_execution_review":{"type":"object","additionalProperties":false,"required":["node_id","path","addresses"],"properties":{"node_id":{"type":"string"},"path":{"type":"string"},"addresses":{"type":"array","items":{"type":"string"},"description":"Existing writable logical workspace bindings at the reviewed root."}}},"workspace_move_review":{"type":"object","additionalProperties":false,"required":["workspace_name","address","source","destination"],"properties":{"workspace_name":{"type":"string"},"address":{"type":"string"},"source":{"$ref":"#/components/schemas/WorkspaceMoveReviewRoot"},"destination":{"$ref":"#/components/schemas/WorkspaceMoveReviewRoot"},"register_destination":{"type":"boolean","description":"Approval also registers this destination with read and write access at cutover."}}},"colab":{"type":"object","required":["spec"],"properties":{"spec":{"type":"object","required":["variant","accelerator","shape"],"properties":{"variant":{"type":"string"},"accelerator":{"type":"string"},"shape":{"type":"string"}}},"runtime":{"type":"string"},"outcome":{"enum":["reused","created"]},"provider_code":{"type":"integer"}}}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ResponseMeta",
        json: r####"{"type":"object","additionalProperties":false,"required":["requestId","serverTimeMs"],"properties":{"requestId":{"type":"string","minLength":1},"serverTimeMs":{"type":"integer","minimum":0}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ApiMetaResponse",
        json: r####"{"type":"object","additionalProperties":false,"required":["data","meta"],"properties":{"data":{"$ref":"#/components/schemas/ApiMeta"},"meta":{"$ref":"#/components/schemas/ResponseMeta"}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "Problem",
        json: r####"{"type":"object","additionalProperties":false,"required":["type","title","status","detail","instance","code","requestId"],"properties":{"type":{"type":"string","format":"uri-reference"},"title":{"type":"string","minLength":1},"status":{"type":"integer","minimum":400,"maximum":599},"detail":{"type":"string","minLength":1},"instance":{"type":"string","format":"uri-reference"},"code":{"type":"string","pattern":"^([a-z][a-z0-9_]*|COLAB_API_DISABLED|INVALID_CLIENT_CONFIG|REDIRECT_URI_MISMATCH|ACCESS_DENIED_TEST_USER)$"},"requestId":{"type":"string","minLength":1},"upgradeUrl":{"type":"string","format":"uri-reference"},"needsForce":{"type":"boolean"},"runningTasks":{"type":"array","items":{"type":"object"}},"restartPreflightFailed":{"type":"boolean"},"retryAfterSec":{"type":"integer","minimum":0},"restartPending":{"type":"boolean"},"action_url":{"type":"string","format":"uri"},"expected_redirect_uri":{"type":"string","format":"uri"},"reason":{"type":"string"}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_AbortAttemptResponse",
        json: r####"{"additionalProperties":true,"properties":{"ok":{"const":true}},"required":["ok"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ActiveAttemptPhase",
        json: r####"{"additionalProperties":false,"description":"Latest retained event's phase for the current running main-lane attempt, captured at the snapshot read head. Absent when that event clears or omits phase, exceeds the 32 KiB read budget, or is missing. Never reconstructed from historical timing traces or another attempt.","properties":{"attemptId":{"type":"string"},"phase":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"projectionRevision":{"minimum":0,"type":"integer"},"turnId":{"type":"string"}},"required":["turnId","attemptId","projectionRevision","phase"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_AppendSettledTurnRequest",
        json: r####"{"additionalProperties":false,"properties":{"actor":{"$ref":"#/components/schemas/ConversationSyncV3_TurnActor"},"commandId":{"maxLength":256,"minLength":1,"type":"string"},"conversation":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"createdAt":{"minimum":0,"type":"integer"},"kind":{"type":"string"},"laneId":{"type":"string"},"projection":{"$ref":"#/components/schemas/ConversationSyncV3_TurnProjection"},"runId":{"type":"string"},"settlement":{"$ref":"#/components/schemas/ConversationSyncV3_AppendSettledTurnSettlement"},"status":{"enum":["completed","interrupted","truncated","failed"],"type":"string"}},"required":["commandId","actor","projection"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_AppendSettledTurnSettlement",
        json: r####"{"additionalProperties":false,"description":"Caller-supplied settlement, without authority to record Coordinator Worker observations.","properties":{"cause":{"type":"string"},"continuation":{"$ref":"#/components/schemas/ConversationSyncV3_TurnContinuation"},"error":{"oneOf":[{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},{"type":"string"},{"type":"null"}]},"evidence":{"$ref":"#/components/schemas/ConversationSyncV3_TurnTerminationEvidence"},"outcome":{"$ref":"#/components/schemas/ConversationSyncV3_TurnOutcome"},"providerFinishReason":{"oneOf":[{"type":"string"},{"type":"null"}]},"resumeOptions":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnResumeOption"},"type":"array"},"retryChain":{"description":"Bounded durable receipts for discarded whole-turn automatic retries.","items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnRetryReceipt"},"maxItems":8,"type":"array"},"streamState":{"oneOf":[{"$ref":"#/components/schemas/ConversationSyncV3_ProviderStreamState"},{"type":"null"}]}},"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_AttemptEvent",
        json: r####"{"additionalProperties":false,"properties":{"attemptId":{"type":"string"},"conversationId":{"type":"string"},"payload":{"additionalProperties":true,"properties":{"attempts":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_AttemptRecord"},"type":"array"},"dispatchState":{"description":"Scheduler detail subordinate to durable attempt status.","enum":["queued","running"],"type":"string"},"event":{"additionalProperties":true,"description":"Raw durable evidence frame (e.g. messages_snapshot,\ntool_compacted) committed inside the same authority\ntransaction as this attempt event. Diagnostic only: it never\nmutates the turn projection, and its durability is what lets\nlive and replayed attempt-event streams carry it.\nThe diagnosticPayload=none stream representation omits this\noptional body; it never changes durable evidence or projection.\n","properties":{"type":{"maxLength":128,"type":"string"}},"required":["type"],"type":"object"},"phase":{},"projection":{"$ref":"#/components/schemas/ConversationSyncV3_TurnProjection"},"projectionPatch":{"$ref":"#/components/schemas/ConversationSyncV3_ProjectionPatch"},"removedQueueIds":{"description":"Queue rows removed in the same commit as this projection; apply only with the accepted attempt event.","items":{"maxLength":256,"minLength":1,"type":"string"},"maxItems":256,"type":"array"},"request":{},"settlement":{"$ref":"#/components/schemas/ConversationSyncV3_TurnSettlement"},"status":{"$ref":"#/components/schemas/ConversationSyncV3_TurnStatus"},"turnState":{"$ref":"#/components/schemas/ConversationSyncV3_TurnRuntimeStateChange"},"turns":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnRecord"},"type":"array"}},"type":"object"},"projectionRevision":{"minimum":0,"type":"integer"},"seq":{"minimum":1,"type":"integer"},"turnId":{"type":"string"},"type":{"enum":["projection_updated","interaction_request","status_changed","terminal_settlement"],"type":"string"}},"required":["conversationId","turnId","attemptId","seq","projectionRevision","type","payload"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_AttemptOperation",
        json: r####"{"enum":["generate","continue","checkpoint_resume","regenerate","answer_guidance","ingest"],"type":"string"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_AttemptRecord",
        json: r####"{"additionalProperties":false,"properties":{"attemptId":{"type":"string"},"baseProjectionRevision":{"minimum":0,"type":"integer"},"commandId":{"type":"string"},"conversationId":{"type":"string"},"createdAt":{"minimum":0,"type":"integer"},"operation":{"$ref":"#/components/schemas/ConversationSyncV3_AttemptOperation"},"queueBinding":{"description":"Present only while this pending attempt is held in the queue lane.","oneOf":[{"$ref":"#/components/schemas/ConversationSyncV3_QueueBinding"},{"type":"null"}]},"resumeAnchor":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"settledAt":{"oneOf":[{"minimum":0,"type":"integer"},{"type":"null"}]},"startedAt":{"description":"Physical execution-worker entry time; null while pending/queued.","oneOf":[{"minimum":0,"type":"integer"},{"type":"null"}]},"status":{"$ref":"#/components/schemas/ConversationSyncV3_AttemptStatus"},"taskId":{"description":"Empty during dispatch preparation; set once accepted by the task scheduler.","type":"string"},"turnId":{"type":"string"}},"required":["attemptId","conversationId","turnId","commandId","taskId","operation","status","baseProjectionRevision","resumeAnchor","createdAt"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_AttemptStatus",
        json: r####"{"description":"Durable attempt lifecycle. A pending attempt may be unbound during dispatch preparation or bound/queued while waiting for a server task slot. Only the fenced physical worker-entry command changes it to running; every other value is terminal.","enum":["pending","running","completed","interrupted","truncated","failed","superseded"],"type":"string"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_BackgroundCommandCompletion",
        json: r####"{"additionalProperties":false,"properties":{"command":{"maxLength":2000,"type":"string"},"commandId":{"maxLength":128,"type":"string"},"exitCode":{"type":"integer"},"interrupted":{"type":"boolean"},"resultPreview":{"maxLength":2000,"type":"string"},"resultTruncated":{"type":"boolean"},"status":{"enum":["completed"],"type":"string"},"timedOut":{"type":"boolean"}},"required":["commandId","status","command","resultPreview","resultTruncated"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_BranchLaneDescriptor",
        json: r####"{"additionalProperties":true,"properties":{"anchorText":{"type":"string"},"icon":{"type":"string"},"kind":{"type":"string"},"label":{"type":"string"},"laneId":{"type":"string"},"parentSelection":{"type":"string"},"title":{"type":"string"}},"required":["laneId"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ConnectionHealth",
        json: r####"{"additionalProperties":false,"properties":{"generation":{"minimum":0,"type":"integer"},"lastFrameAt":{"minimum":0,"type":"number"},"observedAt":{"minimum":0,"type":"number"},"reason":{"type":"string"},"retryCount":{"minimum":0,"type":"integer"},"state":{"$ref":"#/components/schemas/ConversationSyncV3_ConnectionHealthState"},"transport":{"enum":["conversation-sse","task-sse","push-websocket"],"type":"string"}},"required":["state","transport","observedAt","generation"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ConnectionHealthState",
        json: r####"{"enum":["idle","connecting","live","recovering","degraded","offline","closed"],"type":"string"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ConversationChange",
        json: r####"{"additionalProperties":false,"properties":{"attemptId":{"type":"string"},"contract":{"const":"tofu.conversation-sync.event/v1"},"conversationId":{"type":"string"},"occurredAt":{"minimum":0,"type":"integer"},"payload":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"syncSeq":{"minimum":1,"type":"integer"},"turnId":{"type":"string"},"type":{"$ref":"#/components/schemas/ConversationSyncV3_ConversationChangeType"}},"required":["contract","type","conversationId","syncSeq","occurredAt","payload"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ConversationChangeType",
        json: r####"{"enum":["turn.upsert","turn.patch","turn.deleted","attempt.event","conversation.activity"],"type":"string"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ConversationEventSubscription",
        json: r####"{"additionalProperties":false,"properties":{"after":{"description":"The single-conversation stream's replay cursor, with the same lineage resets.","type":"string"},"conversationId":{"maxLength":256,"minLength":1,"type":"string"},"cursorSource":{"enum":["snapshot"],"type":"string"},"streamGeneration":{"maximum":2147483647,"minimum":1,"type":"integer"},"windowBytes":{"description":"The single-conversation stream's windowBytes: catch-up budget and change-page bound, with the same page measure.","maximum":16777216,"minimum":65536,"type":"integer"}},"required":["conversationId","streamGeneration"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ConversationEventSubscriptions",
        json: r####"{"items":{"$ref":"#/components/schemas/ConversationSyncV3_ConversationEventSubscription"},"minItems":1,"type":"array"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ConversationInvalidation",
        json: r####"{"additionalProperties":false,"properties":{"channel":{"const":"notify"},"contract":{"const":"tofu.conversation-sync.invalidation/v1"},"conversationId":{"type":"string"},"cursorHint":{"description":"Ordering hint naming the committed sequence only. It carries no lineage and never resumes replay; a stream reads canonical changes from its own cursor.","type":"string"},"taskId":{"type":"string"},"type":{"const":"conversation.invalidated"},"userId":{"oneOf":[{"type":"string"},{"type":"integer"}]}},"required":["channel","taskId","contract","type","conversationId","cursorHint","userId"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ConversationQueueItem",
        json: r####"{"additionalProperties":false,"properties":{"attemptId":{"type":"string"},"backgroundCommand":{"$ref":"#/components/schemas/ConversationSyncV3_BackgroundCommandCompletion"},"drainPresentationId":{"type":"string"},"fromConv":{"type":"string"},"hasAttachments":{"type":"boolean"},"hasImages":{"type":"boolean"},"hasPdfs":{"type":"boolean"},"hasQuotes":{"type":"boolean"},"hasRefs":{"type":"boolean"},"inputTurnId":{"type":"string"},"isPeerHuman":{"type":"boolean"},"isPeerMessage":{"type":"boolean"},"kind":{"type":"string"},"outputTurnId":{"type":"string"},"position":{"minimum":1,"type":"integer"},"priority":{"minimum":0,"type":"integer"},"queueId":{"type":"string"},"rowInstanceId":{"type":"string"},"sourceMessageId":{"type":"string"},"steerFallback":{"type":"boolean"},"text":{"type":"string"},"timestamp":{"minimum":0,"type":"integer"}},"required":["queueId","position","kind","priority","timestamp","text"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ConversationRoundDirectory",
        json: r####"{"additionalProperties":false,"properties":{"activeRound":{"minimum":1,"type":"integer"},"conversationId":{"type":"string"},"entries":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_ConversationRoundEntry"},"maxItems":100,"type":"array"},"laneId":{"type":"string"},"nextOffset":{"minimum":0,"type":"integer"},"offset":{"minimum":0,"type":"integer"},"ok":{"const":true},"ownerId":{"minimum":1,"type":"integer"},"stale":{"type":"boolean"},"syncSeq":{"minimum":0,"type":"integer"},"totalRounds":{"minimum":0,"type":"integer"}},"required":["ownerId","conversationId","laneId","syncSeq","stale","totalRounds","offset","entries"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ConversationRoundEntry",
        json: r####"{"additionalProperties":false,"properties":{"actor":{"enum":["human","critic","virtual_user"],"type":"string"},"ordinal":{"minimum":0,"type":"integer"},"roundNumber":{"minimum":1,"type":"integer"},"turnId":{"type":"string"}},"required":["turnId","ordinal","actor","roundNumber"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ConversationSessionBoundaryMeta",
        json: r####"{"additionalProperties":false,"properties":{"archivedTurnCount":{"minimum":0,"type":"integer"},"boundaryTurnId":{"type":"string"},"epoch":{"minimum":1,"type":"integer"},"floorOrdinal":{"minimum":0,"type":"integer"},"mode":{"enum":["handoff","blank"],"type":"string"}},"required":["epoch","floorOrdinal","archivedTurnCount","mode"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ConversationStreamClosed",
        json: r####"{"additionalProperties":false,"description":"One multiplexed stream stopped. status is the HTTP status its own connection would have answered (204 superseded or ended, 400 invalid cursor, 404, storage 503, 500); code is the stop reason.","properties":{"code":{"maxLength":128,"minLength":1,"type":"string"},"contract":{"const":"tofu.conversation-sync.stream-closed/v1"},"conversationId":{"type":"string"},"status":{"maximum":599,"minimum":200,"type":"integer"},"type":{"const":"stream.closed"}},"required":["contract","type","conversationId","status","code"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ConversationSyncEvent",
        json: r####"{"oneOf":[{"$ref":"#/components/schemas/ConversationSyncV3_ConversationChange"},{"$ref":"#/components/schemas/ConversationSyncV3_SyncHeartbeat"},{"$ref":"#/components/schemas/ConversationSyncV3_SyncResetRequired"}]}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ConversationSyncMultiplexedEvent",
        json: r####"{"oneOf":[{"$ref":"#/components/schemas/ConversationSyncV3_ConversationSyncEvent"},{"$ref":"#/components/schemas/ConversationSyncV3_ConversationStreamClosed"}]}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ConversationSyncSnapshot",
        json: r####"{"additionalProperties":false,"properties":{"activeAttemptPhase":{"$ref":"#/components/schemas/ConversationSyncV3_ActiveAttemptPhase"},"attempts":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_AttemptRecord"},"type":"array"},"contract":{"const":"tofu.conversation-sync.snapshot/v1"},"conversationId":{"type":"string"},"conversationRevision":{"minimum":0,"type":"integer"},"cursor":{"description":"Lineage cursor at syncSeq, captured in the snapshot's read transaction.","type":"string"},"hasArtifacts":{"description":"True when the owner conversation has any live chat artifact. Present only when artifactHint=has-any; it carries no metadata and false authorizes the browser to project an empty artifact model.","type":"boolean"},"heartbeatIntervalMs":{"minimum":1000,"type":"integer"},"ok":{"const":true},"pushWithheld":{"type":"boolean"},"queueItems":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_ConversationQueueItem"},"type":"array"},"scope":{"$ref":"#/components/schemas/ConversationSyncV3_ThreadScope"},"serverBootId":{"type":"string"},"sessionBoundary":{"$ref":"#/components/schemas/ConversationSyncV3_ConversationSessionBoundaryMeta"},"settings":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"sharedToolDocuments":{"$ref":"#/components/schemas/ConversationSyncV3_SnapshotSharedToolDocuments","description":"Request-local content-addressed values removed from repeated tool round fields, including active Turns whose exact fields are restored before replay. Omitted unless segmentPayload=refs finds a repeated document large enough to amortize its reference."},"snapshotProjectionRefs":{"$ref":"#/components/schemas/ConversationSyncV3_SnapshotProjectionReferences","description":"Request-local per-Turn references for exact terminal projection fields duplicated by stable segments. The generated browser restores each value before TurnStore and discards this dictionary."},"syncSeq":{"minimum":0,"type":"integer"},"turnWindow":{"$ref":"#/components/schemas/ConversationSyncV3_ConversationTurnWindow"},"turns":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnRecord"},"type":"array"}},"required":["ok","contract","scope","conversationId","conversationRevision","syncSeq","cursor","serverBootId","heartbeatIntervalMs","settings","turns","attempts","queueItems"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ConversationToolEffectInspection",
        json: r####"{"additionalProperties":false,"properties":{"contract":{"const":"tofu.conversation-sync.tool-effect-inspection/v1","type":"string"},"conversationId":{"type":"string"},"ok":{"const":true,"type":"boolean"},"operationId":{"pattern":"^[a-f0-9]{32}$","type":"string"},"outcome":{"$ref":"#/components/schemas/ConversationSyncV3_ToolEffectInspectionOutcome"},"reason":{"$ref":"#/components/schemas/ConversationSyncV3_ToolEffectInspectionReason"},"turnId":{"type":"string"}},"required":["ok","contract","conversationId","turnId","operationId","outcome","reason"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ConversationTurnPage",
        json: r####"{"additionalProperties":false,"properties":{"attempts":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_AttemptRecord"},"maxItems":256,"type":"array"},"beforeOrdinal":{"maximum":9223372036854775807,"minimum":0,"type":"integer"},"contract":{"const":"tofu.conversation-sync.turn-page/v1"},"conversationId":{"type":"string"},"conversationRevision":{"minimum":0,"type":"integer"},"cursor":{"description":"Lineage cursor at the head this page is exact for.","type":"string"},"hasMore":{"type":"boolean"},"laneId":{"maxLength":128,"minLength":1,"type":"string"},"nextBeforeOrdinal":{"oneOf":[{"maximum":9223372036854775807,"minimum":0,"type":"integer"},{"type":"null"}]},"ok":{"const":true},"sharedToolDocuments":{"$ref":"#/components/schemas/ConversationSyncV3_SnapshotSharedToolDocuments"},"snapshotProjectionRefs":{"$ref":"#/components/schemas/ConversationSyncV3_SnapshotProjectionReferences"},"syncSeq":{"minimum":0,"type":"integer"},"totalTurns":{"minimum":0,"type":"integer"},"turns":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnRecord"},"maxItems":256,"type":"array"}},"required":["ok","contract","conversationId","conversationRevision","syncSeq","cursor","laneId","beforeOrdinal","nextBeforeOrdinal","hasMore","totalTurns","turns","attempts"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ConversationTurnRead",
        json: r####"{"additionalProperties":false,"properties":{"contract":{"const":"tofu.conversation-sync.turn-read/v1","type":"string"},"ok":{"const":true,"type":"boolean"},"turn":{"$ref":"#/components/schemas/ConversationSyncV3_TurnRecord"}},"required":["ok","contract","turn"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ConversationTurnToolResult",
        json: r####"{"additionalProperties":false,"properties":{"contract":{"const":"tofu.conversation-sync.tool-result/v1","type":"string"},"conversationId":{"type":"string"},"ok":{"const":true,"type":"boolean"},"projectionRevision":{"minimum":1,"type":"integer"},"results":{"items":{"anyOf":[{"$ref":"#/components/schemas/ConversationSyncV3_TurnToolDisplayMetadata"},{"type":"string"},{"type":"number"},{"type":"boolean"},{"type":"array"},{"type":"null"}]},"type":"array"},"roundIndex":{"minimum":0,"type":"integer"},"toolCallId":{"type":"string"},"toolContent":{"type":"string"},"turnId":{"type":"string"}},"required":["ok","contract","conversationId","turnId","toolCallId","roundIndex","projectionRevision","toolContent"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ConversationTurnWindow",
        json: r####"{"additionalProperties":false,"properties":{"hasMore":{"type":"boolean"},"laneId":{"const":"main"},"nextBeforeOrdinal":{"oneOf":[{"maximum":9223372036854775807,"minimum":0,"type":"integer"},{"type":"null"}]},"totalTurns":{"minimum":0,"type":"integer"}},"required":["laneId","nextBeforeOrdinal","hasMore","totalTurns"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ConversationUsageRecovery",
        json: r####"{"additionalProperties":false,"properties":{"budget":{"$ref":"#/components/schemas/ConversationSyncV3_UsageRecoveryBudget"},"conversationId":{"type":"string"},"ok":{"const":true},"reason":{"enum":["ready","not_applicable","operation_unconfirmed","configuration_unavailable","budget_insufficient"],"type":"string"},"sourceProjectionRevision":{"minimum":0,"type":"integer"},"sourceTurnId":{"type":"string"},"state":{"enum":["ready","blocked"],"type":"string"}},"required":["ok","conversationId","sourceTurnId","sourceProjectionRevision","state","reason","budget"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_CoordinatorWorkerObservation",
        json: r####"{"additionalProperties":false,"properties":{"attemptId":{"maxLength":256,"minLength":1,"type":"string"},"deliveryStatus":{"oneOf":[{"maxLength":64,"type":"string"},{"type":"null"}]},"resultRevision":{"minimum":0,"type":"integer"}},"required":["attemptId","resultRevision","deliveryStatus"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_CreateAttemptRequest",
        json: r####"{"additionalProperties":false,"properties":{"commandId":{"maxLength":256,"minLength":1,"type":"string"},"config":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"discardLaterTurnIds":{"description":"The owner's acknowledgement that this regenerate may discard exactly these later Turns: the deletion closure a LaterTurnsRefusal listed. Omit it for the lane tail and for the resume operations, which discard nothing. Any set other than the current closure (a Turn arrived or was deleted since) refuses with later_turns_changed. Accepted only from the owner's own request; Coordinators, the Router, Workers and automatic recovery can never send it.","items":{"maxLength":128,"minLength":1,"type":"string"},"type":"array","uniqueItems":true},"expectedInputProjectionRevision":{"minimum":0,"type":"integer"},"expectedProjectionRevision":{"minimum":0,"type":"integer"},"guidanceId":{"maxLength":256,"minLength":1,"type":"string"},"humanResponse":{"maxLength":32768,"minLength":1,"type":"string"},"inputUpdate":{},"operation":{"$ref":"#/components/schemas/ConversationSyncV3_TurnResumeOperation"},"resumeAnchor":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"}},"required":["commandId","operation","expectedProjectionRevision","config"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_CreateLaneRequest",
        json: r####"{"additionalProperties":false,"properties":{"anchorText":{"type":"string"},"expectedProjectionRevision":{"minimum":0,"type":"integer"},"kind":{"type":"string"},"parentSelection":{"type":"string"},"title":{"maxLength":500,"type":"string"}},"required":["expectedProjectionRevision"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_CreateTurnRequest",
        json: r####"{"additionalProperties":false,"properties":{"actor":{"$ref":"#/components/schemas/ConversationSyncV3_TurnActor"},"commandId":{"maxLength":256,"minLength":1,"type":"string"},"config":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"conversation":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"injectMode":{"enum":["steer","queue"],"type":"string"},"inputTurn":{},"kind":{"type":"string"},"laneId":{"type":"string"},"message":{},"parentTurnId":{"oneOf":[{"type":"string"},{"type":"null"}]},"runId":{"type":"string"},"turnIntent":{"$ref":"#/components/schemas/ConversationSyncV3_TurnIntentPayload"}},"required":["commandId","config"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_DeleteTurnsRequest",
        json: r####"{"additionalProperties":false,"properties":{"turnIds":{"items":{"type":"string"},"maxItems":2000,"type":"array"}},"required":["turnIds"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ExecutePlanRequest",
        json: r####"{"additionalProperties":false,"properties":{"commandId":{"maxLength":256,"minLength":1,"type":"string"},"config":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"contextMode":{"enum":["current","fresh"],"type":"string"},"expectedProjectionRevision":{"minimum":0,"type":"integer"},"planId":{"$ref":"#/components/schemas/ConversationSyncV3_PlanId"}},"required":["commandId","expectedProjectionRevision","planId","contextMode","config"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_FileChangesCommandRequest",
        json: r####"{"additionalProperties":false,"properties":{"commandId":{"maxLength":256,"minLength":1,"type":"string"},"expectedProjectionRevision":{"minimum":0,"type":"integer"}},"required":["commandId","expectedProjectionRevision"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_FlowUsageAccounting",
        json: r####"{"additionalProperties":false,"properties":{"complete":{"type":"boolean"},"completeInvocations":{"minimum":0,"type":"integer"},"costCompleteness":{"enum":["empty","missing","partial","complete"],"type":"string"},"invocations":{"minimum":0,"type":"integer"},"pricedInvocations":{"minimum":0,"type":"integer"},"recordedApiRounds":{"minimum":0,"type":"integer"},"reportedInvocations":{"minimum":0,"type":"integer"},"usageCompleteness":{"enum":["empty","missing","partial","complete"],"type":"string"}},"required":["invocations","reportedInvocations","completeInvocations","pricedInvocations","recordedApiRounds","usageCompleteness","costCompleteness","complete"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_InspectorRef",
        json: r####"{"additionalProperties":false,"properties":{"roundNum":{"minimum":1,"type":"integer"},"taskId":{"maxLength":256,"minLength":1,"type":"string"},"turn":{"description":"Opaque invocation-scoped token; pass unchanged to the owner-authorized request payload API.","maxLength":256,"minLength":1,"type":"string"}},"required":["taskId","roundNum","turn"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_InvocationToolEffectInspection",
        json: r####"{"additionalProperties":false,"properties":{"contract":{"const":"tofu.invocation.tool-effect-inspection/v1","type":"string"},"conversationId":{"type":"string"},"invocationId":{"type":"string"},"ok":{"const":true,"type":"boolean"},"operationId":{"pattern":"^[a-f0-9]{32}$","type":"string"},"outcome":{"$ref":"#/components/schemas/ConversationSyncV3_ToolEffectInspectionOutcome"},"reason":{"$ref":"#/components/schemas/ConversationSyncV3_ToolEffectInspectionReason"}},"required":["ok","contract","conversationId","invocationId","operationId","outcome","reason"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_InvocationToolEffectInspectionReference",
        json: r####"{"additionalProperties":false,"properties":{"conversationId":{"maxLength":256,"minLength":1,"type":"string"},"invocationId":{"maxLength":512,"minLength":1,"type":"string"},"operationId":{"pattern":"^[a-f0-9]{32}$","type":"string"},"ownerScope":{"pattern":"^[a-f0-9]{24}$","type":"string"}},"required":["conversationId","invocationId","operationId","ownerScope"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_JsonObject",
        json: r####"{"additionalProperties":true,"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_LaterTurnSummary",
        json: r####"{"additionalProperties":false,"properties":{"actor":{"$ref":"#/components/schemas/ConversationSyncV3_TurnActor"},"createdAt":{"minimum":0,"type":"integer"},"kind":{"type":"string"},"laneId":{"type":"string"},"preview":{"maxLength":160,"type":"string"},"status":{"type":"string"},"turnId":{"type":"string"}},"required":["turnId","laneId","actor","kind","status","createdAt","preview"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_LaterTurnsClosure",
        json: r####"{"additionalProperties":false,"description":"Every Turn a regenerate of a non-tail Turn would discard: the later Turns of its lane plus every branch lane rooted in them, oldest first. turnIds is the exact acknowledgement the owner sends back as discardLaterTurnIds.","properties":{"count":{"minimum":0,"type":"integer"},"turnIds":{"items":{"type":"string"},"type":"array"},"turns":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_LaterTurnSummary"},"type":"array"}},"required":["count","turnIds","turns"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_LaterTurnsRefusal",
        json: r####"{"additionalProperties":true,"description":"409 body of a regenerate that would discard later Turns. kind later_turns_unacknowledged: no acknowledgement was sent; later_turns_changed: the acknowledgement named another closure (a Turn arrived or was deleted since). Nothing was written either way.","properties":{"error":{"additionalProperties":true,"properties":{"kind":{"enum":["later_turns_unacknowledged","later_turns_changed"],"type":"string"},"message":{"type":"string"}},"required":["kind","message"],"type":"object"},"laterTurns":{"$ref":"#/components/schemas/ConversationSyncV3_LaterTurnsClosure"},"ok":{"const":false}},"required":["ok","error","laterTurns"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_PlanId",
        json: r####"{"pattern":"^plan_[0-9a-f]{24}$","type":"string"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ProjectFileWriteReconciliation",
        json: r####"{"additionalProperties":false,"properties":{"basePath":{"minLength":1,"type":"string"},"changeId":{"pattern":"^[a-f0-9]{32}$","type":"string"},"kind":{"const":"project_file_write","type":"string"},"path":{"minLength":1,"type":"string"},"postBytes":{"minimum":0,"type":"integer"},"postDigest":{"pattern":"^[a-f0-9]{64}$","type":"string"},"rootIdentity":{"items":{"minimum":0,"type":"integer"},"maxItems":2,"minItems":2,"type":"array"},"taskId":{"minLength":1,"type":"string"}},"required":["kind","changeId","basePath","path","taskId","rootIdentity","postDigest","postBytes"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ProjectionPatch",
        json: r####"{"additionalProperties":false,"properties":{"baseRevision":{"minimum":0,"type":"integer"},"operations":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_ProjectionPatchOperation"},"maxItems":20000,"type":"array"},"targetRevision":{"minimum":0,"type":"integer"},"version":{"const":1}},"required":["version","baseRevision","targetRevision","operations"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ProjectionPatchOperation",
        json: r####"{"oneOf":[{"additionalProperties":false,"properties":{"op":{"const":"set"},"path":{"$ref":"#/components/schemas/ConversationSyncV3_ProjectionPatchPath"},"value":{}},"required":["op","path","value"],"type":"object"},{"additionalProperties":false,"properties":{"op":{"const":"remove"},"path":{"$ref":"#/components/schemas/ConversationSyncV3_ProjectionPatchPath"}},"required":["op","path"],"type":"object"},{"additionalProperties":false,"properties":{"op":{"const":"append"},"path":{"$ref":"#/components/schemas/ConversationSyncV3_ProjectionPatchPath"},"value":{"items":{},"type":"array"}},"required":["op","path","value"],"type":"object"},{"additionalProperties":false,"properties":{"length":{"minimum":0,"type":"integer"},"op":{"const":"truncate"},"path":{"$ref":"#/components/schemas/ConversationSyncV3_ProjectionPatchPath"}},"required":["op","path","length"],"type":"object"},{"additionalProperties":false,"properties":{"op":{"const":"append_text"},"path":{"$ref":"#/components/schemas/ConversationSyncV3_ProjectionPatchPath"},"value":{"type":"string"}},"required":["op","path","value"],"type":"object"}]}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ProjectionPatchPath",
        json: r####"{"items":{"oneOf":[{"type":"string"},{"minimum":0,"type":"integer"}]},"type":"array"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ProviderStreamState",
        json: r####"{"enum":["provider_finished","client_aborted","premature_close","malformed_stream","semantic_progress_timeout","no_actionable_output","empty_response","tool_payload_missing","unknown"],"type":"string"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_QueueBinding",
        json: r####"{"additionalProperties":false,"properties":{"queueId":{"maxLength":256,"minLength":1,"type":"string"},"state":{"const":"pending"}},"required":["queueId","state"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_QueueCancelResponse",
        json: r####"{"additionalProperties":false,"properties":{"cancelled":{"type":"boolean"},"conversationId":{"type":"string"},"conversationRevision":{"minimum":0,"type":"integer"},"deletedTurnIds":{"items":{"type":"string"},"maxItems":2,"type":"array"},"inputTurn":{"oneOf":[{"$ref":"#/components/schemas/ConversationSyncV3_TurnRecord"},{"type":"null"}]},"ok":{"const":true},"queueId":{"type":"string"}},"required":["ok","conversationId","conversationRevision","queueId","cancelled","deletedTurnIds"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_RawArchiveRef",
        json: r####"{"additionalProperties":false,"properties":{"archiveId":{"type":"string"},"byteCount":{"minimum":0,"type":"integer"},"integrity":{"enum":["complete","partial"],"type":"string"},"sha256":{"pattern":"^[0-9a-f]{64}$","type":"string"},"summary":{"type":"string"},"truncationReason":{"enum":["attempt_limit","quota_exhausted","secret_scrubbed","transport_interrupted"],"type":"string"}},"required":["summary","byteCount","sha256","integrity"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_RecordPerceptionRequest",
        json: r####"{"additionalProperties":false,"properties":{"attemptId":{"maxLength":128,"minLength":1,"type":"string"},"clientDroppedBefore":{"maximum":2147483647,"minimum":0,"type":"integer"},"clientId":{"maxLength":64,"minLength":1,"type":"string"},"detailKey":{"maxLength":160,"type":"string"},"durationMs":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"generation":{"maximum":2147483647,"minimum":0,"type":"integer"},"healthState":{"$ref":"#/components/schemas/ConversationSyncV3_ConnectionHealthState"},"kind":{"enum":["phase_painted","terminal_painted","transport_degraded","transport_recovered"],"type":"string"},"observationId":{"maxLength":160,"minLength":1,"pattern":"^[A-Za-z0-9][A-Za-z0-9._:~-]*$","type":"string"},"observedAt":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"paintedAt":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"phase":{"maxLength":80,"type":"string"},"projectionRevision":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"reason":{"maxLength":160,"type":"string"},"receivedAt":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"retryCount":{"maximum":2147483647,"minimum":0,"type":"integer"},"serverEmittedAt":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"visibility":{"enum":["visible","hidden"],"type":"string"}},"required":["observationId","attemptId","kind","clientId"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_RecoverUsageRequest",
        json: r####"{"additionalProperties":false,"properties":{"budget":{"$ref":"#/components/schemas/ConversationSyncV3_UsageRecoveryBudget"},"commandId":{"maxLength":256,"minLength":1,"type":"string"},"confirmed":{"const":true},"expectedProjectionRevision":{"minimum":0,"type":"integer"}},"required":["commandId","expectedProjectionRevision","confirmed","budget"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_RouteModelRef",
        json: r####"{"additionalProperties":false,"properties":{"creator_id":{"maxLength":256,"minLength":1,"type":"string"},"model_id":{"maxLength":256,"minLength":1,"type":"string"}},"required":["creator_id","model_id"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_RouteProviderOfferingRef",
        json: r####"{"additionalProperties":false,"properties":{"offering_id":{"maxLength":256,"minLength":1,"type":"string"},"provider_id":{"maxLength":256,"minLength":1,"type":"string"}},"required":["provider_id","offering_id"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_RouteSnapshot",
        json: r####"{"additionalProperties":false,"properties":{"actual_model":{"oneOf":[{"$ref":"#/components/schemas/ConversationSyncV3_RouteModelRef"},{"type":"null"}]},"connection_id":{"maxLength":256,"type":"string"},"contract_version":{"const":"tofu.route-snapshot/v2"},"credential":{"oneOf":[{"$ref":"#/components/schemas/ConversationSyncV3_RouteSnapshotCredential"},{"type":"null"}]},"degradation_reasons":{"items":{"maxLength":256,"type":"string"},"maxItems":16,"type":"array"},"deployment_id":{"maxLength":256,"type":"string"},"legacy":{"type":"boolean"},"offering_id":{"maxLength":256,"type":"string"},"preferred_provider_id":{"maxLength":256,"type":"string"},"provider_id":{"maxLength":256,"type":"string"},"provider_scoped_selection":{"oneOf":[{"$ref":"#/components/schemas/ConversationSyncV3_RouteProviderOfferingRef"},{"type":"null"}]},"recorded_at":{"minimum":0,"type":"number"},"selected_model":{"oneOf":[{"$ref":"#/components/schemas/ConversationSyncV3_RouteModelRef"},{"type":"null"}]},"transitions":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_RouteSnapshotTransition"},"maxItems":32,"type":"array"},"wire_model_id":{"maxLength":256,"type":"string"}},"required":["contract_version","selected_model","provider_scoped_selection","preferred_provider_id","actual_model","provider_id","offering_id","deployment_id","connection_id","credential","wire_model_id","transitions","degradation_reasons","recorded_at"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_RouteSnapshotCredential",
        json: r####"{"additionalProperties":false,"properties":{"credential_id":{"maxLength":256,"type":"string"},"key_hint":{"maxLength":64,"type":"string"},"kind":{"maxLength":64,"type":"string"}},"required":["credential_id","kind","key_hint"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_RouteSnapshotTransition",
        json: r####"{"additionalProperties":false,"properties":{"cause":{"maxLength":128,"type":"string"},"from":{"oneOf":[{"$ref":"#/components/schemas/ConversationSyncV3_RouteTransitionEndpoint"},{"type":"null"}]},"kind":{"enum":["initial","provider_failover","model_fallback"],"type":"string"},"reason":{"maxLength":256,"type":"string"},"to":{"$ref":"#/components/schemas/ConversationSyncV3_RouteTransitionEndpoint"}},"required":["kind","from","to","reason"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_RouteTransitionEndpoint",
        json: r####"{"additionalProperties":false,"properties":{"deployment_id":{"maxLength":256,"type":"string"},"offering_id":{"maxLength":256,"type":"string"},"provider_id":{"maxLength":256,"type":"string"}},"required":["provider_id","offering_id","deployment_id"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_SnapshotDocumentKey",
        json: r####"{"pattern":"^sha256:[0-9a-f]{64}$","type":"string"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_SnapshotDocumentReferences",
        json: r####"{"additionalProperties":false,"maxProperties":2,"minProperties":1,"properties":{"results":{"$ref":"#/components/schemas/ConversationSyncV3_SnapshotDocumentKey"},"toolContent":{"$ref":"#/components/schemas/ConversationSyncV3_SnapshotDocumentKey"}},"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_SnapshotProjectionReferences",
        json: r####"{"additionalProperties":{"$ref":"#/components/schemas/ConversationSyncV3_SnapshotTurnProjectionReferences"},"maxProperties":4096,"minProperties":1,"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_SnapshotRoundThinkingReferences",
        json: r####"{"additionalProperties":{"minLength":1,"type":"string"},"maxProperties":4096,"minProperties":1,"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_SnapshotSharedToolDocuments",
        json: r####"{"additionalProperties":{},"maxProperties":256,"minProperties":1,"propertyNames":{"$ref":"#/components/schemas/ConversationSyncV3_SnapshotDocumentKey"},"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_SnapshotToolResultReference",
        json: r####"{"additionalProperties":false,"description":"Snapshot-only read presentation. Missing inline toolContent means explicitly deferred output, never empty output. Detail is display-only and must not mutate TurnStore or a live projection patch base.","properties":{"chars":{"minimum":4097,"type":"integer"},"conversationId":{"maxLength":256,"minLength":1,"type":"string"},"fields":{"items":{"enum":["toolContent","results"],"type":"string"},"minItems":1,"type":"array","uniqueItems":true},"ownerScope":{"pattern":"^[0-9a-f]{24}$","type":"string"},"preview":{"maxLength":240,"type":"string"},"projectionRevision":{"maximum":9223372036854775807,"minimum":1,"type":"integer"},"roundIndex":{"maximum":2147483647,"minimum":0,"type":"integer"},"toolCallId":{"minLength":1,"type":"string"},"turnId":{"maxLength":128,"minLength":1,"type":"string"}},"required":["conversationId","turnId","toolCallId","roundIndex","projectionRevision","ownerScope","preview","chars"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_SnapshotTurnProjectionReferences",
        json: r####"{"additionalProperties":false,"maxProperties":2,"minProperties":1,"properties":{"content":{"minLength":1,"type":"string"},"roundThinking":{"$ref":"#/components/schemas/ConversationSyncV3_SnapshotRoundThinkingReferences"}},"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_SyncHeartbeat",
        json: r####"{"additionalProperties":false,"properties":{"contract":{"const":"tofu.conversation-sync.event/v1"},"conversationId":{"type":"string"},"cursor":{"description":"The stream's last delivered cursor, verbatim: the cursor it resumed from until it delivers a change.","type":"string"},"degraded":{"type":"boolean"},"pushWithheld":{"type":"boolean"},"serverBootId":{"type":"string"},"type":{"const":"sync.heartbeat"}},"required":["contract","type","conversationId","cursor","serverBootId","degraded"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_SyncResetRequired",
        json: r####"{"additionalProperties":false,"properties":{"contract":{"const":"tofu.conversation-sync.event/v1"},"conversationId":{"type":"string"},"cursor":{"description":"Lineage cursor at the authority head the reset was decided at. The client re-anchors with one snapshot; this cursor never acknowledges the changes it skipped.","type":"string"},"reason":{"description":"cursor_expired: the cursor's change, or one after it, left replay retention and its lineage cannot be proven in this authority open. cursor_invalid: this authority does not hold the cursor's change at its sequence, either beyond the head or because crash recovery or a restore gave the sequence to another change. protocol_mismatch: the cursor was issued before cursors carried lineage. replay_exceeds_window: the missed suffix outgrew the catch-up budget. server_restarted is reserved.","enum":["cursor_expired","cursor_invalid","server_restarted","protocol_mismatch","replay_exceeds_window"],"type":"string"},"type":{"const":"sync.reset_required"}},"required":["contract","type","conversationId","cursor","reason"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ThreadScope",
        json: r####"{"additionalProperties":false,"properties":{"kind":{"enum":["conversation","diagnostic","paper_report"],"type":"string"},"ownerId":{"oneOf":[{"type":"string"},{"type":"integer"}]},"threadId":{"maxLength":256,"minLength":1,"type":"string"}},"required":["kind","ownerId","threadId"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ToolEffectInspectionOutcome",
        json: r####"{"enum":["file_published","file_not_published","unknown"],"type":"string"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ToolEffectInspectionReason",
        json: r####"{"enum":["undo_committed","prepared_file_applied","prepared_file_unpublished","checkpoint_batch_unentered","unsupported","missing_evidence","evidence_conflict","evidence_unavailable","writer_active","acknowledged"],"type":"string"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ToolEffectInspectionReference",
        json: r####"{"additionalProperties":false,"properties":{"conversationId":{"maxLength":256,"minLength":1,"type":"string"},"operationId":{"pattern":"^[a-f0-9]{32}$","type":"string"},"ownerScope":{"pattern":"^[a-f0-9]{24}$","type":"string"},"turnId":{"maxLength":128,"minLength":1,"type":"string"}},"required":["conversationId","turnId","operationId","ownerScope"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ToolExecutionEffect",
        json: r####"{"additionalProperties":false,"properties":{"inspection":{"$ref":"#/components/schemas/ConversationSyncV3_ToolEffectInspectionReference"},"invocationInspection":{"$ref":"#/components/schemas/ConversationSyncV3_InvocationToolEffectInspectionReference"},"operationId":{"pattern":"^[a-f0-9]{32}$","type":"string"},"reconciliation":{"$ref":"#/components/schemas/ConversationSyncV3_ProjectFileWriteReconciliation"},"recovery":{"enum":["read_only","idempotent","reconcile"],"type":"string"},"scope":{"description":"Attempt records belong to the durable Turn; invocation records to a registered child task. Non-read-only intents commit before handler entry. Process-only execution has no restart durability promise.","enum":["attempt","invocation","process"],"type":"string"},"state":{"description":"Entered is a write-ahead possibility, not proof of success; returned means a handler response was captured, not that a background operation finished.","enum":["entered","returned","unknown","not_started"],"type":"string"}},"required":["operationId","state","recovery","scope"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_ToolResultEvidence",
        json: r####"{"additionalProperties":false,"properties":{"artifactRef":{"maxLength":256,"type":"string"},"contractVersion":{"enum":["tofu.tool-result-evidence/v1"],"type":"string"},"cursor":{"maxLength":2048,"type":"string"},"envelopeBytes":{"maximum":1000000000,"minimum":0,"type":"integer"},"error":{"additionalProperties":false,"properties":{"code":{"maxLength":96,"type":"string"},"message":{"maxLength":500,"type":"string"},"next_action":{"maxLength":300,"type":"string"},"retryable":{"type":"boolean"}},"required":["code","retryable","next_action","message"],"type":"object"},"evidenceId":{"maxLength":128,"type":"string"},"executionStatus":{"enum":["ok","success","done","error","failed","rejected","aborted","cancelled","partial","unknown"],"type":"string"},"freshness":{"additionalProperties":false,"properties":{"observedAtMs":{"minimum":0,"type":"integer"},"worldVersion":{"maxLength":256,"type":"string"}},"required":["observedAtMs","worldVersion"],"type":"object"},"projectionKind":{"enum":["text","json_value","summary_items","partial","error"],"type":"string"},"rawBytes":{"maximum":1000000000,"minimum":0,"type":"integer"},"resultContractVersion":{"description":"Preserve current v2 envelopes and the known durable legacy l0 evidence identity without relabeling stored results.","enum":["tofu.tool-result/v2","tofu.tool-result/l0"],"type":"string"},"resultId":{"maxLength":128,"type":"string"},"retentionCoverage":{"enum":["complete","partial","unavailable","unknown"],"type":"string"},"sourceCoverage":{"enum":["complete","partial","unknown"],"type":"string"},"status":{"enum":["ok","partial","error"],"type":"string"},"truncated":{"type":"boolean"},"viewCoverage":{"enum":["complete","partial","unknown"],"type":"string"},"visibleBytes":{"maximum":1000000000,"minimum":0,"type":"integer"}},"required":["contractVersion","resultContractVersion","status","projectionKind","truncated","rawBytes","visibleBytes","envelopeBytes","evidenceId"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnActivityEntry",
        json: r####"{"additionalProperties":false,"properties":{"action":{"maxLength":48,"type":"string"},"anchorBlockId":{"maxLength":320,"type":"string"},"anchorPosition":{"enum":["before","after","producer-start"],"type":"string"},"anchorToolRoundNum":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"archiveId":{"maxLength":160,"type":"string"},"attempt":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"attemptId":{"maxLength":256,"type":"string"},"attemptScope":{"maxLength":24,"type":"string"},"count":{"maximum":2147483647,"minimum":1,"type":"integer"},"detail":{"maxLength":400,"type":"string"},"detailArgs":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"detailKey":{"maxLength":160,"type":"string"},"durationMs":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"endedAt":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"envelopeKind":{"maxLength":160,"type":"string"},"failureStage":{"maxLength":80,"type":"string"},"fromModel":{"maxLength":160,"type":"string"},"id":{"maxLength":160,"minLength":1,"type":"string"},"keyHint":{"maxLength":64,"type":"string"},"kind":{"enum":["model","tool","status","error","system"],"type":"string"},"llmRound":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"messagesAfter":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"messagesBefore":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"model":{"maxLength":160,"type":"string"},"occurredAt":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"parentSpanId":{"maxLength":160,"type":"string"},"phase":{"maxLength":80,"type":"string"},"providerId":{"maxLength":160,"type":"string"},"reasonCode":{"maxLength":160,"type":"string"},"reductionPercent":{"maximum":100,"minimum":0,"type":"integer"},"requestLevel":{"maxLength":24,"type":"string"},"requestTag":{"maxLength":80,"type":"string"},"roundNum":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"routeDecision":{"maxLength":80,"type":"string"},"routeId":{"maxLength":160,"type":"string"},"routeMode":{"maxLength":24,"type":"string"},"seq":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"severity":{"enum":["info","warning","error"],"type":"string"},"spanId":{"maxLength":160,"minLength":1,"type":"string"},"startedAt":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"status":{"enum":["started","running","waiting","succeeded","failed","skipped","switched","aborted","superseded"],"type":"string"},"statusCode":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"summary":{"maxLength":180,"type":"string"},"summaryArgs":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"summaryCalls":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"maxItems":16,"type":"array"},"summaryKey":{"maxLength":160,"type":"string"},"summaryModel":{"maxLength":160,"type":"string"},"summaryProviderId":{"maxLength":160,"type":"string"},"summarySelectedModel":{"maxLength":160,"type":"string"},"taskId":{"maxLength":256,"type":"string"},"taskModel":{"maxLength":160,"type":"string"},"timingMode":{"maxLength":24,"type":"string"},"toModel":{"maxLength":160,"type":"string"},"tokenCountKind":{"maxLength":24,"type":"string"},"tokensAfter":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"tokensBefore":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"toolCallId":{"maxLength":160,"type":"string"},"toolName":{"maxLength":160,"type":"string"},"trigger":{"maxLength":80,"type":"string"}},"required":["id","spanId","seq","occurredAt","kind","status","severity","count"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnActivityTimeline",
        json: r####"{"additionalProperties":false,"properties":{"blockId":{"const":"activity-timeline"},"droppedCount":{"maximum":2147483647,"minimum":0,"type":"integer"},"entries":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnActivityEntry"},"maxItems":128,"type":"array"},"version":{"const":1}},"required":["blockId","version","entries"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnActor",
        json: r####"{"enum":["human","assistant","planner","critic","virtual_user"],"type":"string"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnBrainDispatch",
        json: r####"{"additionalProperties":false,"properties":{"answered":{"type":"boolean"},"epicId":{"type":"string"},"epicTitle":{"type":"string"},"method":{"type":"string"},"originatorConv":{"type":"string"},"originatorTitle":{"type":"string"},"route":{"type":"string"}},"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnChannelOrigin",
        json: r####"{"additionalProperties":false,"properties":{"channel":{"type":"string"},"eventIds":{"items":{"type":"string"},"type":"array"},"thread":{"type":"string"},"title":{"type":"string"}},"required":["channel","thread"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnClientPerceptionObservation",
        json: r####"{"additionalProperties":false,"properties":{"attemptId":{"maxLength":128,"type":"string"},"clientDroppedBefore":{"maximum":2147483647,"minimum":0,"type":"integer"},"clientId":{"maxLength":64,"type":"string"},"clockSkewSuspected":{"type":"boolean"},"detailKey":{"maxLength":160,"type":"string"},"durationMs":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"generation":{"maximum":2147483647,"minimum":0,"type":"integer"},"healthState":{"$ref":"#/components/schemas/ConversationSyncV3_ConnectionHealthState"},"kind":{"enum":["phase_painted","terminal_painted","transport_degraded","transport_recovered"],"type":"string"},"observationId":{"maxLength":160,"minLength":1,"type":"string"},"observedAt":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"paintedAt":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"phase":{"maxLength":80,"type":"string"},"projectionRevision":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"reason":{"maxLength":160,"type":"string"},"receivedAt":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"recordedAt":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"renderMs":{"maximum":600000,"minimum":0,"type":"integer"},"retryCount":{"maximum":2147483647,"minimum":0,"type":"integer"},"serverEmittedAt":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"taskId":{"maxLength":256,"type":"string"},"transportMs":{"maximum":86400000,"minimum":0,"type":"integer"},"visibility":{"enum":["visible","hidden"],"type":"string"}},"required":["observationId","kind","taskId","attemptId","clientId","recordedAt"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnCommandResponse",
        json: r####"{"additionalProperties":true,"properties":{"aborted":{"type":"boolean"},"attempt":{"$ref":"#/components/schemas/ConversationSyncV3_AttemptRecord"},"blockId":{"type":"string"},"conversationId":{"type":"string"},"conversationRevision":{"minimum":0,"type":"integer"},"cursor":{"type":"string"},"deletedTurnIds":{"description":"Turns discarded atomically by this command. Only regenerate supersedes the later lane tail, including branches rooted there, before dispatch, and only the exact closure the owner acknowledged in discardLaterTurnIds; it also clears the target's checkpoint. Resume operations preserve the target's checkpoint and every later Turn, so they report an empty list, as does the lane tail. Live descendants refuse either command without deleting history or starting work.","items":{"type":"string"},"type":"array"},"idempotentReplay":{"type":"boolean"},"injectionId":{"type":"string"},"latestTurn":{"$ref":"#/components/schemas/ConversationSyncV3_TurnRecord"},"ok":{"const":true},"position":{"minimum":0,"type":"integer"},"queueId":{"type":"string"},"queueItem":{"$ref":"#/components/schemas/ConversationSyncV3_ConversationQueueItem"},"queued":{"type":"boolean"},"steerFallback":{"type":"boolean"},"steered":{"type":"boolean"},"submittedTurn":{"$ref":"#/components/schemas/ConversationSyncV3_TurnRecord"},"turn":{"$ref":"#/components/schemas/ConversationSyncV3_TurnRecord"}},"required":["ok","conversationId","conversationRevision"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnCompaction",
        json: r####"{"additionalProperties":false,"properties":{"archiveId":{"type":"string"},"blockId":{"type":"string"},"conversationId":{"type":"string"},"estimatedPromptTokens":{"minimum":0,"type":"integer"},"foldedToolRounds":{"minimum":0,"type":"integer"},"messagesAfter":{"minimum":0,"type":"integer"},"messagesBefore":{"minimum":0,"type":"integer"},"reductionPercent":{"maximum":100,"minimum":0,"type":"integer"},"timestamp":{"minimum":0,"type":"integer"},"tokensAfter":{"minimum":0,"type":"integer"},"tokensBefore":{"minimum":0,"type":"integer"},"trigger":{"type":"string"}},"required":["blockId"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnContentSegment",
        json: r####"{"oneOf":[{"$ref":"#/components/schemas/ConversationSyncV3_TurnTextSegment"},{"$ref":"#/components/schemas/ConversationSyncV3_TurnThinkingSegment"},{"$ref":"#/components/schemas/ConversationSyncV3_TurnToolUseSegment"},{"$ref":"#/components/schemas/ConversationSyncV3_TurnSystemNoteSegment"}]}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnContextSnapshot",
        json: r####"{"additionalProperties":false,"properties":{"blockId":{"type":"string"},"snapshot":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"}},"required":["blockId","snapshot"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnContinuation",
        json: r####"{"additionalProperties":false,"properties":{"attemptId":{"type":"string"},"turnId":{"type":"string"}},"required":["turnId","attemptId"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnControlOutcome",
        json: r####"{"additionalProperties":false,"properties":{"displayContent":{"type":"string"},"endTurnReason":{"oneOf":[{"maxLength":64,"type":"string"},{"type":"null"}]},"idleWait":{"type":"boolean"},"silent":{"type":"boolean"}},"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnConversationReference",
        json: r####"{"additionalProperties":true,"properties":{"id":{"type":"string"},"title":{"type":"string"}},"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnDocumentAttachment",
        json: r####"{"additionalProperties":true,"properties":{"archivePath":{"maxLength":4096,"type":"string"},"isScanned":{"type":"boolean"},"kind":{"maxLength":32,"type":"string"},"method":{"type":"string"},"name":{"type":"string"},"pages":{"minimum":0,"type":"integer"},"sizeBytes":{"minimum":0,"type":"integer"},"text":{"type":"string"},"textLength":{"minimum":0,"type":"integer"},"workspacePath":{"maxLength":4096,"type":"string"}},"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnEvidenceLedger",
        json: r####"{"additionalProperties":false,"description":"Turn-scoped grounded evidence handles (S1.., M1..) emitted by tool execution for streaming citations and side-by-side media presentation without inflating model prose.","properties":{"media":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnEvidenceMedia"},"type":"array"},"sources":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnEvidenceSource"},"type":"array"},"version":{"const":1}},"required":["version","sources","media"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnEvidenceMedia",
        json: r####"{"additionalProperties":false,"properties":{"alt":{"maxLength":1000,"minLength":1,"type":"string"},"assetId":{"maxLength":256,"type":"string"},"caption":{"maxLength":1000,"type":"string"},"height":{"maximum":65536,"minimum":1,"type":"integer"},"id":{"pattern":"^M[1-9][0-9]{0,5}$","type":"string"},"kind":{"enum":["image"],"type":"string"},"mime":{"maxLength":64,"type":"string"},"sourceId":{"pattern":"^S[1-9][0-9]{0,5}$","type":"string"},"toolCallId":{"maxLength":256,"type":"string"},"url":{"maxLength":2048,"type":"string"},"width":{"maximum":65536,"minimum":1,"type":"integer"}},"required":["id","kind","alt"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnEvidenceSource",
        json: r####"{"additionalProperties":false,"properties":{"domain":{"maxLength":256,"type":"string"},"excerpt":{"maxLength":4000,"type":"string"},"fetched":{"type":"boolean"},"id":{"pattern":"^S[1-9][0-9]{0,5}$","type":"string"},"published":{"maxLength":128,"type":"string"},"publisher":{"maxLength":256,"type":"string"},"source":{"maxLength":128,"type":"string"},"title":{"maxLength":1000,"minLength":1,"type":"string"},"toolCallId":{"maxLength":256,"type":"string"},"url":{"maxLength":2048,"minLength":1,"type":"string"}},"required":["id","url","title"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnFileChange",
        json: r####"{"additionalProperties":true,"properties":{"action":{"type":"string"},"changeId":{"maxLength":160,"type":"string"},"count":{"minimum":0,"type":"integer"},"mainFile":{"maxLength":512,"type":"string"},"mcpServer":{"maxLength":160,"type":"string"},"ok":{"type":"boolean"},"path":{"type":"string"},"pending":{"type":"boolean"},"projectId":{"maxLength":160,"type":"string"},"root":{"type":"string"},"rootPath":{"maxLength":4096,"type":"string"},"source":{"enum":["local","overleaf"],"type":"string"},"sourceHash":{"maxLength":64,"type":"string"},"sourceRevision":{"maxLength":40,"type":"string"},"undoAvailable":{"description":"An explicit false is a capability denial, not a failure to edit. Auxiliary manually integrated worktree facts do not authorize the local single-root undo gateway to mutate the canonical checkout.","type":"boolean"}},"required":["path"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnFileChangesBlock",
        json: r####"{"additionalProperties":false,"properties":{"blockId":{"type":"string"},"commandId":{"type":"string"},"count":{"minimum":0,"type":"integer"},"effect":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"error":{},"files":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnFileChange"},"type":"array"},"state":{"enum":["applied","undoing","undone","redoing","error"],"type":"string"},"taskId":{"type":"string"},"truncated":{"type":"boolean"},"undoAvailable":{"type":"boolean"}},"required":["blockId","count","files"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnForwardedFrom",
        json: r####"{"additionalProperties":false,"properties":{"conversationId":{"type":"string"},"excerpt":{"maxLength":64,"type":"string"},"instructionId":{"type":"string"},"question":{"type":"string"},"questionId":{"maxLength":256,"type":"string"},"steerId":{"type":"string"},"turnId":{"type":"string"}},"required":["conversationId","turnId"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnImageAttachment",
        json: r####"{"additionalProperties":true,"properties":{"attachmentId":{"type":"string"},"caption":{"type":"string"},"mimeType":{"type":"string"},"name":{"type":"string"},"pdfImageSource":{"type":"string"},"pdfName":{"type":"string"},"pdfPage":{"minimum":1,"type":"integer"},"pdfTotal":{"minimum":1,"type":"integer"},"preview":{"type":"string"},"sizeKB":{"oneOf":[{"type":"number"},{"type":"string"}]},"sourceTool":{"type":"string"},"toolCallId":{"type":"string"}},"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnImageGeneration",
        json: r####"{"additionalProperties":false,"properties":{"blockId":{"type":"string"},"error":{},"mode":{"enum":["generate","edit","batch"],"type":"string"},"results":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnImageGenerationResult"},"type":"array"},"status":{"enum":["running","completed","failed","cancelled"],"type":"string"}},"required":["blockId","mode","status","results"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnImageGenerationResult",
        json: r####"{"additionalProperties":false,"properties":{"aspectRatio":{"type":"string"},"elapsedSeconds":{"minimum":0,"type":"number"},"error":{"type":"string"},"errorType":{"type":"string"},"fileSize":{"minimum":0,"type":"integer"},"imageUrl":{"type":"string"},"model":{"type":"string"},"ok":{"type":"boolean"},"prompt":{"type":"string"},"providerId":{"type":"string"},"remoteImageUrl":{"type":"string"},"resolution":{"type":"string"},"responseText":{"type":"string"}},"required":["ok","prompt","model"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnInjectionPayload",
        json: r####"{"additionalProperties":false,"properties":{"agentId":{"maxLength":160,"type":"string"},"elapsed":{"maxLength":64,"type":"string"},"error":{"maxLength":2000,"type":"string"},"kind":{"enum":["swarm_update","task_notification"],"type":"string"},"outputFile":{"maxLength":512,"type":"string"},"pending":{"oneOf":[{"minimum":0,"type":"integer"},{"type":"null"}]},"preview":{"maxLength":8000,"type":"string"},"previewTruncated":{"type":"boolean"},"role":{"maxLength":80,"type":"string"},"running":{"oneOf":[{"minimum":0,"type":"integer"},{"type":"null"}]},"status":{"maxLength":64,"type":"string"},"tokens":{"maxLength":64,"type":"string"}},"required":["kind"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnInjectionPreview",
        json: r####"{"additionalProperties":true,"properties":{"agentId":{"type":"string"},"backgroundCommand":{"$ref":"#/components/schemas/ConversationSyncV3_BackgroundCommandCompletion"},"commandId":{"type":"string"},"fromConv":{"type":"string"},"injectionPayload":{"$ref":"#/components/schemas/ConversationSyncV3_TurnInjectionPayload"},"queueId":{"description":"Exact durable delivery intent consumed by this receipt; never inferred from command text.","maxLength":256,"minLength":1,"type":"string"},"text":{"type":"string"},"textTruncated":{"type":"boolean"}},"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnIntentPayload",
        json: r####"{"additionalProperties":false,"properties":{"displayLabel":{"maxLength":500,"type":"string"},"intent":{"maxLength":128,"minLength":1,"pattern":"^[a-z][a-z0-9._-]{0,127}$","type":"string"},"params":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"}},"required":["intent"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnLastRoundUsage",
        json: r####"{"additionalProperties":false,"properties":{"keyName":{"maxLength":160,"type":"string"},"keyTail":{"maxLength":32,"type":"string"},"model":{"maxLength":512,"type":"string"},"providerId":{"maxLength":160,"type":"string"},"reasoningResolution":{"$ref":"#/components/schemas/ConversationSyncV3_TurnReasoningResolution"},"resolvedModel":{"maxLength":512,"type":"string"},"round":{"oneOf":[{"maximum":2147483647,"minimum":0,"type":"integer"},{"maxLength":24,"type":"string"}]},"tag":{"maxLength":80,"type":"string"},"tokensIn":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"tokensOut":{"maximum":9007199254740991,"minimum":0,"type":"integer"}},"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnMediaAttachment",
        json: r####"{"additionalProperties":false,"properties":{"attachmentId":{"maxLength":128,"minLength":1,"type":"string"},"avgFrameBytes":{"minimum":0,"type":"integer"},"durationSeconds":{"minimum":0,"type":"number"},"error":{"maxLength":2000,"type":"string"},"frameCount":{"minimum":0,"type":"integer"},"height":{"minimum":0,"type":"integer"},"kind":{"enum":["document","video"],"type":"string"},"method":{"type":"string"},"mimeType":{"maxLength":255,"type":"string"},"name":{"maxLength":240,"minLength":1,"type":"string"},"pages":{"minimum":0,"type":"integer"},"previewUrl":{"type":"string"},"sizeBytes":{"minimum":0,"type":"integer"},"sourceUrl":{"type":"string"},"status":{"enum":["processing","ready","failed","unavailable"],"type":"string"},"textChars":{"minimum":0,"type":"integer"},"transcriptStatus":{"type":"string"},"width":{"minimum":0,"type":"integer"}},"required":["attachmentId","kind","name","status"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnMessageInjection",
        json: r####"{"additionalProperties":true,"properties":{"agentIds":{"items":{"type":"string"},"type":"array"},"author":{"$ref":"#/components/schemas/ConversationSyncV3_TurnSteerAuthor"},"blockId":{"type":"string"},"count":{"minimum":0,"type":"integer"},"deliveryState":{"description":"A human steer pending model consumption, confirmed delivered to this Turn, or requeued for the next human Turn after missing the final model boundary. Only the user-steer lane uses this field.","enum":["pending","delivered","queued"],"type":"string"},"previews":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnInjectionPreview"},"type":"array"},"queueId":{"type":"string"},"round":{"minimum":0,"type":"integer"}},"required":["blockId"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnModelRoute",
        json: r####"{"additionalProperties":false,"properties":{"kind":{"enum":["selected","role_tier"],"type":"string"},"resolvedModel":{"maxLength":160,"type":"string"},"role":{"maxLength":80,"type":"string"},"selectedModel":{"maxLength":160,"type":"string"},"tier":{"enum":["light","standard","heavy"],"type":"string"}},"required":["selectedModel","resolvedModel","role","tier","kind"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnMutationResponse",
        json: r####"{"additionalProperties":true,"properties":{"conversationRevision":{"minimum":0,"type":"integer"},"cursor":{"type":"string"},"deletedTurnIds":{"items":{"type":"string"},"type":"array"},"ok":{"const":true},"turn":{"$ref":"#/components/schemas/ConversationSyncV3_TurnRecord"},"turns":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnRecord"},"type":"array"}},"required":["ok","conversationRevision"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnOrchestration",
        json: r####"{"additionalProperties":false,"properties":{"approved":{"type":"boolean"},"flowNodeId":{"type":"string"},"flowRunId":{"type":"string"},"goalRunId":{"description":"Explicit durable Goal identity; distinct from the Turn execution attempt runId.","type":"string"},"iteration":{"oneOf":[{"minimum":0,"type":"integer"},{"type":"string"}]},"modelRoute":{"$ref":"#/components/schemas/ConversationSyncV3_TurnModelRoute"},"nextPhase":{"type":"string"},"stuck":{"type":"boolean"},"usageAccounting":{"$ref":"#/components/schemas/ConversationSyncV3_FlowUsageAccounting"}},"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnOrigin",
        json: r####"{"additionalProperties":false,"properties":{"autopilotRunId":{"type":"string"},"blockId":{"type":"string"},"boardTaskId":{"type":"string"},"brain":{"$ref":"#/components/schemas/ConversationSyncV3_TurnBrainDispatch"},"channel":{"$ref":"#/components/schemas/ConversationSyncV3_TurnChannelOrigin"},"forwardedFrom":{"$ref":"#/components/schemas/ConversationSyncV3_TurnForwardedFrom"},"initiator":{"enum":["human","autopilot","proactive","timer","brain","peer","operator","swarm","channel"],"type":"string"},"peerHuman":{"type":"boolean"},"scheduledTaskId":{"type":"string"},"sourceConversationId":{"type":"string"}},"required":["blockId","initiator"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnOutcome",
        json: r####"{"enum":["completed","interrupted","truncated","failed"],"type":"string"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnPlanExecution",
        json: r####"{"additionalProperties":false,"properties":{"blockId":{"const":"plan-execution"},"contextMode":{"enum":["current","fresh"],"type":"string"},"planId":{"$ref":"#/components/schemas/ConversationSyncV3_PlanId"},"planText":{"maxLength":64000,"minLength":1,"type":"string"},"sourceProjectionRevision":{"minimum":0,"type":"integer"},"sourceTurnId":{"type":"string"}},"required":["blockId","planId","sourceTurnId","sourceProjectionRevision","contextMode","planText"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnProjection",
        json: r####"{"additionalProperties":false,"properties":{"_autopilotRunId":{"type":"string"},"_bgCommandInjects":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnMessageInjection"},"type":"array"},"_boardTaskId":{"type":"string"},"_brainDispatch":{"type":"boolean"},"_brainEpic":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"_branchLanes":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_BranchLaneDescriptor"},"type":"array"},"_compactionArchiveId":{"type":"string"},"_compactions":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"type":"array"},"_ctx":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"_estimatedPromptTokens":{"minimum":0,"type":"integer"},"_flowApproved":{"type":"boolean"},"_flowIteration":{"oneOf":[{"minimum":0,"type":"integer"},{"type":"string"}]},"_flowNextPhase":{"type":"string"},"_flowNodeId":{"type":"string"},"_flowPlannerIteration":{"oneOf":[{"minimum":0,"type":"integer"},{"type":"string"}]},"_flowRunId":{"type":"string"},"_foldedToolRounds":{"minimum":0,"type":"integer"},"_fromConv":{"type":"string"},"_inboxInjects":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnMessageInjection"},"type":"array"},"_initiator":{"type":"string"},"_isCompactionSummary":{"type":"boolean"},"_isFlowPlanner":{"type":"boolean"},"_isFlowReview":{"type":"boolean"},"_isStuck":{"type":"boolean"},"_isVirtualUser":{"type":"boolean"},"_peerHuman":{"type":"boolean"},"_peerInjects":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnMessageInjection"},"type":"array"},"_peerMessage":{"type":"boolean"},"_proactive":{"type":"boolean"},"_proactiveTaskId":{"type":"string"},"_showingTranslation":{"type":"boolean"},"_stallNudges":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnStallInjection"},"type":"array"},"_swarmAutoContinue":{"type":"boolean"},"_timer":{"type":"boolean"},"_translateDone":{"type":"boolean"},"_translateError":{},"_translateFailed":{},"_translateModel":{"type":"string"},"_translatePartial":{"type":"string"},"_translatePartialByRound":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"_translateSkippedReason":{"type":"string"},"_translateStatus":{"type":"string"},"_translateStatusKind":{"type":"string"},"_translateTaskId":{"type":"string"},"_userSteerInjects":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnMessageInjection"},"type":"array"},"activityTimeline":{"$ref":"#/components/schemas/ConversationSyncV3_TurnActivityTimeline"},"apiRounds":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"type":"array"},"attachments":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnMediaAttachment"},"type":"array"},"backgroundCommand":{"$ref":"#/components/schemas/ConversationSyncV3_BackgroundCommandCompletion"},"boardTaskId":{"type":"string"},"compaction":{"$ref":"#/components/schemas/ConversationSyncV3_TurnCompaction"},"content":{"type":"string"},"contextSnapshot":{"$ref":"#/components/schemas/ConversationSyncV3_TurnContextSnapshot"},"controlOutcome":{"$ref":"#/components/schemas/ConversationSyncV3_TurnControlOutcome"},"convRefs":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnConversationReference"},"type":"array"},"cost":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"error":{},"evidenceLedger":{"$ref":"#/components/schemas/ConversationSyncV3_TurnEvidenceLedger"},"fallbackFrom":{"type":"string"},"fallbackKind":{"type":"string"},"fallbackModel":{"type":"string"},"fallbackReason":{"type":"string"},"fileChanges":{"$ref":"#/components/schemas/ConversationSyncV3_TurnFileChangesBlock"},"imageGeneration":{"$ref":"#/components/schemas/ConversationSyncV3_TurnImageGeneration"},"images":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnImageAttachment"},"type":"array"},"lastRoundUsage":{"$ref":"#/components/schemas/ConversationSyncV3_TurnLastRoundUsage"},"model":{"type":"string"},"modifiedFileList":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnFileChange"},"type":"array"},"modifiedFiles":{"minimum":0,"type":"integer"},"modifiedFilesTruncated":{"type":"boolean"},"orchestration":{"$ref":"#/components/schemas/ConversationSyncV3_TurnOrchestration"},"origin":{"$ref":"#/components/schemas/ConversationSyncV3_TurnOrigin"},"originalContent":{"type":"string"},"pdfTexts":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnDocumentAttachment"},"type":"array"},"planExecution":{"$ref":"#/components/schemas/ConversationSyncV3_TurnPlanExecution"},"preset":{"type":"string"},"proposedPlan":{"$ref":"#/components/schemas/ConversationSyncV3_TurnProposedPlan"},"provenance":{"$ref":"#/components/schemas/ConversationSyncV3_TurnProvenance"},"providerId":{"type":"string"},"provider_id":{"type":"string"},"replyQuotes":{"items":{"type":"string"},"type":"array"},"rolledBack":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnRolledBackEntry"},"maxItems":4,"type":"array"},"routeSnapshot":{"$ref":"#/components/schemas/ConversationSyncV3_RouteSnapshot"},"segments":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnContentSegment"},"type":"array"},"sessionBoundary":{"$ref":"#/components/schemas/ConversationSyncV3_TurnSessionBoundary"},"thinking":{"type":"string"},"thinkingDepth":{"oneOf":[{"type":"string"},{"type":"number"}]},"timestamp":{"oneOf":[{"type":"number"},{"type":"string"}]},"timingTrace":{"$ref":"#/components/schemas/ConversationSyncV3_TurnTimingTrace"},"todoState":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"toolRounds":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnToolRound"},"type":"array"},"translatedContent":{"type":"string"},"translation":{"$ref":"#/components/schemas/ConversationSyncV3_TurnTranslation"},"turnIntent":{"$ref":"#/components/schemas/ConversationSyncV3_TurnIntentPayload"},"usage":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"usageComplete":{"type":"boolean"},"usageRecovery":{"additionalProperties":false,"description":"Human-confirmed new-budget receipt; never evidence that earlier unknown usage was settled.","properties":{"budget":{"$ref":"#/components/schemas/ConversationSyncV3_UsageRecoveryBudget"},"sourceProjectionRevision":{"minimum":0,"type":"integer"},"sourceTurnId":{"type":"string"}},"required":["sourceTurnId","sourceProjectionRevision","budget"],"type":"object"},"videos":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnVideoAttachment"},"type":"array"},"waitingOn":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"wakeEvent":{"$ref":"#/components/schemas/ConversationSyncV3_TurnWakeEvent"}},"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnProjectionChange",
        json: r####"{"additionalProperties":false,"properties":{"baseProjectionRevision":{"minimum":0,"type":"integer"},"projectionPatch":{"$ref":"#/components/schemas/ConversationSyncV3_ProjectionPatch"},"targetProjectionRevision":{"minimum":0,"type":"integer"},"turnId":{"type":"string"},"updatedAt":{"minimum":0,"type":"integer"}},"required":["turnId","baseProjectionRevision","targetProjectionRevision","updatedAt","projectionPatch"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnProposedPlan",
        json: r####"{"additionalProperties":false,"properties":{"blockId":{"const":"proposed-plan"},"format":{"const":"markdown"},"planId":{"$ref":"#/components/schemas/ConversationSyncV3_PlanId"},"revision":{"const":1},"text":{"maxLength":64000,"minLength":1,"type":"string"}},"required":["blockId","planId","revision","format","text"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnProvenance",
        json: r####"{"additionalProperties":false,"properties":{"blockId":{"type":"string"},"mcpLoginHint":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"mcpToolsDelta":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"memoryPrefetch":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"preferencesApplied":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"preferencesLearned":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"type":"array"},"projectPathChange":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"relatedConversations":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"toolCatalogDelta":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"}},"required":["blockId"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnReasoningResolution",
        json: r####"{"additionalProperties":false,"description":"Selected-slot compiler evidence, not provider hidden computation or catalog inference.","properties":{"actualMode":{"maxLength":160,"type":"string"},"actualValue":{"maxLength":160,"type":"string"},"effective":{"maxLength":160,"type":"string"},"reason":{"maxLength":160,"type":"string"},"requested":{"maxLength":160,"type":"string"},"requestedValue":{"maxLength":160,"type":"string"},"source":{"maxLength":160,"type":"string"}},"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnRecord",
        json: r####"{"additionalProperties":false,"properties":{"actor":{"$ref":"#/components/schemas/ConversationSyncV3_TurnActor"},"conversationId":{"type":"string"},"createdAt":{"minimum":0,"type":"integer"},"currentAttemptId":{"oneOf":[{"type":"string"},{"type":"null"}]},"kind":{"type":"string"},"laneId":{"type":"string"},"modelContextRevision":{"description":"Authority-derived context version. Declared display-only settled enrichment advances projectionRevision/CAS but not this version. Real model content and execution changes remain invalidating.","minimum":0,"type":"integer"},"ordinal":{"minimum":0,"type":"integer"},"parentTurnId":{"oneOf":[{"type":"string"},{"type":"null"}]},"presentationId":{"description":"Stable browser identity across optimistic acceptance, queue activation, and reconnect.","type":"string"},"projection":{"$ref":"#/components/schemas/ConversationSyncV3_TurnProjection"},"projectionRevision":{"minimum":0,"type":"integer"},"runId":{"type":"string"},"settlement":{"$ref":"#/components/schemas/ConversationSyncV3_TurnSettlement"},"status":{"$ref":"#/components/schemas/ConversationSyncV3_TurnStatus"},"turnId":{"type":"string"},"updatedAt":{"minimum":0,"type":"integer"}},"required":["turnId","presentationId","conversationId","laneId","ordinal","actor","kind","runId","status","projection","projectionRevision","settlement","createdAt","updatedAt"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnResumeOperation",
        json: r####"{"description":"Continue, checkpoint_resume and answer_guidance resume one logical Turn from retained evidence in place and never delete history: every later lane Turn and branch rooted there is preserved, and the resumed model context still reads only the lane prefix through the target. A live later Turn refuses the entire command. Internal successor execution identities fence stale writes and do not introduce a user-visible attempt or reset logical rounds. Regenerate instead clears the target's checkpoint and starts over; on a Turn that is not its lane's tail it atomically discards the later lane tail, including branches rooted there, only when discardLaterTurnIds names exactly that closure, and otherwise refuses with LaterTurnsRefusal and writes nothing.","enum":["continue","checkpoint_resume","regenerate","answer_guidance"],"type":"string"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnResumeOption",
        json: r####"{"additionalProperties":false,"properties":{"anchor":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"operation":{"$ref":"#/components/schemas/ConversationSyncV3_TurnResumeOperation"}},"required":["operation","anchor"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnRetryReceipt",
        json: r####"{"additionalProperties":false,"properties":{"at":{"minimum":0,"type":"number"},"attempt":{"minimum":1,"type":"integer"},"backoff_s":{"minimum":0,"type":"number"},"detail":{"maxLength":300,"type":"string"},"failureAttribution":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"kind":{"maxLength":64,"type":"string"}},"required":["attempt","kind","backoff_s","at"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnRolledBackEntry",
        json: r####"{"additionalProperties":false,"properties":{"at":{"minimum":1,"type":"integer"},"attemptId":{"type":"string"},"blockId":{"type":"string"},"content":{"type":"string"},"thinking":{"type":"string"}},"required":["blockId"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnRuntimeStateChange",
        json: r####"{"additionalProperties":false,"properties":{"actor":{"$ref":"#/components/schemas/ConversationSyncV3_TurnActor"},"currentAttemptId":{"oneOf":[{"type":"string"},{"type":"null"}]},"kind":{"type":"string"},"settlement":{"$ref":"#/components/schemas/ConversationSyncV3_TurnSettlement"},"status":{"$ref":"#/components/schemas/ConversationSyncV3_TurnStatus"},"turnId":{"type":"string"},"updatedAt":{"minimum":0,"type":"integer"}},"required":["turnId","status","currentAttemptId","settlement","updatedAt"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnSessionBoundary",
        json: r####"{"additionalProperties":false,"properties":{"archivedTurnCount":{"minimum":0,"type":"integer"},"blockId":{"type":"string"},"clearedAt":{"minimum":0,"type":"integer"},"epoch":{"minimum":1,"type":"integer"},"floorOrdinal":{"minimum":0,"type":"integer"},"handoff":{"$ref":"#/components/schemas/ConversationSyncV3_TurnSessionBoundaryHandoff"},"mode":{"enum":["handoff","blank"],"type":"string"},"summary":{"type":"string"}},"required":["blockId","epoch","mode","clearedAt","floorOrdinal","archivedTurnCount"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnSessionBoundaryHandoff",
        json: r####"{"additionalProperties":false,"properties":{"activeWorkers":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnSessionBoundaryItem"},"type":"array"},"deliverablesCount":{"minimum":0,"type":"integer"},"openQuestions":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnSessionBoundaryItem"},"type":"array"},"openTasks":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnSessionBoundaryItem"},"type":"array"},"recentIntent":{"items":{"type":"string"},"type":"array"},"stateBrief":{"type":"string"}},"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnSessionBoundaryItem",
        json: r####"{"additionalProperties":false,"properties":{"detail":{"type":"string"},"id":{"type":"string"},"status":{"type":"string"},"title":{"type":"string"}},"required":["title"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnSettlement",
        json: r####"{"additionalProperties":false,"properties":{"cause":{"type":"string"},"continuation":{"$ref":"#/components/schemas/ConversationSyncV3_TurnContinuation"},"coordinatorWorkerObservations":{"additionalProperties":{"$ref":"#/components/schemas/ConversationSyncV3_CoordinatorWorkerObservation"},"description":"Worker result receipts observed by a completed Coordinator Turn, keyed by assignment ID.","minProperties":1,"propertyNames":{"maxLength":256,"minLength":1,"type":"string"},"type":"object"},"error":{"oneOf":[{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},{"type":"string"},{"type":"null"}]},"evidence":{"$ref":"#/components/schemas/ConversationSyncV3_TurnTerminationEvidence"},"outcome":{"$ref":"#/components/schemas/ConversationSyncV3_TurnOutcome"},"providerFinishReason":{"oneOf":[{"type":"string"},{"type":"null"}]},"resumeOptions":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnResumeOption"},"type":"array"},"retryChain":{"description":"Bounded durable receipts for discarded whole-turn automatic retries.","items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnRetryReceipt"},"maxItems":8,"type":"array"},"streamState":{"oneOf":[{"$ref":"#/components/schemas/ConversationSyncV3_ProviderStreamState"},{"type":"null"}]}},"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnStallInjection",
        json: r####"{"additionalProperties":true,"properties":{"badge":{"type":"string"},"blockId":{"type":"string"},"failedRound":{"minimum":0,"type":"integer"},"max":{"minimum":0,"type":"integer"},"prompt":{"type":"string"},"round":{"minimum":0,"type":"integer"},"tool":{"type":"string"}},"required":["blockId"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnStatus",
        json: r####"{"description":"Durable lifecycle state. pending means accepted but no execution worker has entered; running means a worker has physically entered the attempt; every other value is terminal.","enum":["pending","running","completed","interrupted","truncated","failed"],"type":"string"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnSteerAuthor",
        json: r####"{"additionalProperties":false,"properties":{"actor":{"$ref":"#/components/schemas/ConversationSyncV3_TurnActor"},"origin":{"$ref":"#/components/schemas/ConversationSyncV3_TurnOrigin"},"text":{"description":"Complete authored text (originalContent before any input translation).","minLength":1,"type":"string"}},"required":["actor","text"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnSystemNoteSegment",
        json: r####"{"additionalProperties":true,"properties":{"action":{"default":"prompt","enum":["prompt","stop","tool-policy","continue"],"type":"string"},"attemptId":{"type":"string"},"blockId":{"type":"string"},"injectionId":{"type":"string"},"llmRound":{"oneOf":[{"minimum":0,"type":"integer"},{"type":"null"}]},"noteKind":{"enum":["intent-stall","todo-continuation","system-intervention","context-injection","session-context","deliberate-silence"],"type":"string"},"reason":{"maxLength":160,"type":"string"},"taskId":{"type":"string"},"text":{"maxLength":16384,"type":"string"},"type":{"const":"system_note"}},"required":["type","blockId","text","noteKind"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnTerminationEvidence",
        json: r####"{"enum":["provider_finish","legacy_finish","provider_limit","user_abort","provider_stream_failure","generation_error","missing_completion_evidence","external_authority","system_recovery"],"type":"string"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnTextSegment",
        json: r####"{"additionalProperties":true,"properties":{"attemptId":{"type":"string"},"blockId":{"type":"string"},"deliverable":{"type":"boolean"},"llmRound":{"oneOf":[{"minimum":0,"type":"integer"},{"type":"null"}]},"modelText":{"type":"string"},"resumable":{"type":"boolean"},"taskId":{"type":"string"},"terminal":{"type":"boolean"},"text":{"type":"string"},"translatedText":{"type":"string"},"turn_display":{"type":"boolean"},"type":{"const":"text"}},"required":["type","blockId","text"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnThinkingSegment",
        json: r####"{"additionalProperties":true,"properties":{"attemptId":{"type":"string"},"blockId":{"type":"string"},"deliverable":{"type":"boolean"},"llmRound":{"oneOf":[{"minimum":0,"type":"integer"},{"type":"null"}]},"signature":{"description":"Opaque provider signature of this reasoning. Never rendered; refs views of terminal Turns omit it.","type":"string"},"taskId":{"type":"string"},"terminal":{"type":"boolean"},"text":{"type":"string"},"translatedText":{"type":"string"},"type":{"const":"thinking"}},"required":["type","blockId","text"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnThreadSnapshot",
        json: r####"{"additionalProperties":false,"properties":{"attempts":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_AttemptRecord"},"type":"array"},"queueItems":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_ConversationQueueItem"},"type":"array"},"scope":{"$ref":"#/components/schemas/ConversationSyncV3_ThreadScope"},"turns":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnRecord"},"type":"array"}},"required":["scope","turns","attempts","queueItems"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnTimingGap",
        json: r####"{"additionalProperties":false,"properties":{"tEnd":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"tStart":{"maximum":9007199254740991,"minimum":0,"type":"integer"}},"required":["tStart","tEnd"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnTimingOverBudgetSpan",
        json: r####"{"additionalProperties":false,"properties":{"budgetMs":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"elapsedMs":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"kind":{"maxLength":80,"type":"string"},"name":{"maxLength":400,"type":"string"},"spanId":{"maxLength":256,"type":"string"}},"required":["spanId","kind","name","elapsedMs","budgetMs"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnTimingSpan",
        json: r####"{"additionalProperties":false,"properties":{"attrs":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"budgetMs":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"depth":{"maximum":64,"minimum":0,"type":"integer"},"kind":{"maxLength":80,"type":"string"},"name":{"maxLength":400,"type":"string"},"overBudget":{"type":"boolean"},"parent":{"oneOf":[{"maxLength":256,"type":"string"},{"type":"null"}]},"spanId":{"maxLength":256,"type":"string"},"status":{"enum":["running","done","error","aborted","unknown"],"type":"string"},"tEnd":{"oneOf":[{"maximum":9007199254740991,"minimum":0,"type":"integer"},{"type":"null"}]},"tStart":{"oneOf":[{"maximum":9007199254740991,"minimum":0,"type":"integer"},{"type":"null"}]},"truncated":{"type":"boolean"}},"required":["spanId","parent","depth","kind","name","tStart","tEnd","status","attrs"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnTimingStatusEntry",
        json: r####"{"additionalProperties":false,"properties":{"active":{"minimum":0,"type":"number"},"attempt":{"minimum":0,"type":"number"},"attention":{"enum":["progress","wait","stall"],"type":"string"},"bucket":{"maxLength":80,"type":"string"},"capacity":{"minimum":0,"type":"number"},"count":{"maximum":2147483647,"minimum":1,"type":"integer"},"detail":{"maxLength":400,"type":"string"},"detailArgs":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"detailKey":{"maxLength":160,"type":"string"},"id":{"maxLength":160,"type":"string"},"lastObservedAt":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"model":{"maxLength":160,"type":"string"},"phase":{"maxLength":80,"type":"string"},"queuePosition":{"minimum":0,"type":"number"},"queued":{"minimum":0,"type":"number"},"reason":{"maxLength":160,"type":"string"},"roundNum":{"minimum":0,"type":"number"},"statusCode":{"minimum":0,"type":"number"},"tEnd":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"tStart":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"terminalBoundary":{"type":"boolean"},"waitSeconds":{"minimum":0,"type":"number"}},"required":["id","phase","attention","tStart","lastObservedAt","count"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnTimingSummary",
        json: r####"{"additionalProperties":false,"properties":{"admissionWaitMs":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"approvalWaitMs":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"compactionMs":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"failedAttemptMs":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"finalizeMs":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"flowStepMs":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"llmMs":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"orchestrationMs":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"overBudget":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnTimingOverBudgetSpan"},"maxItems":256,"type":"array"},"retryWaitMs":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"roundPrepMs":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"roundSettleMs":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"spawnWaitMs":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"startupMs":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"toolMs":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"totalMs":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"ttftMs":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"unattributedMs":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"waitMs":{"maximum":9007199254740991,"minimum":0,"type":"integer"}},"required":["totalMs","llmMs","toolMs","waitMs","compactionMs","approvalWaitMs","unattributedMs","ttftMs","overBudget"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnTimingTrace",
        json: r####"{"additionalProperties":false,"properties":{"clientObservationDroppedCount":{"maximum":2147483647,"minimum":0,"type":"integer"},"clientObservations":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnClientPerceptionObservation"},"maxItems":64,"type":"array"},"clockSource":{"enum":["server-monotonic","legacy-wall","mixed"],"type":"string"},"compacted":{"type":"boolean"},"coverage":{"enum":["full","partial"],"type":"string"},"coverageReason":{"maxLength":80,"type":"string"},"detailCompacted":{"type":"boolean"},"droppedGaps":{"maximum":2147483647,"minimum":0,"type":"integer"},"droppedSpans":{"maximum":2147483647,"minimum":0,"type":"integer"},"eventLogAvailable":{"type":"boolean"},"eventsAvailable":{"type":"boolean"},"gaps":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnTimingGap"},"maxItems":128,"type":"array"},"overBudgetDroppedCount":{"maximum":2147483647,"minimum":0,"type":"integer"},"running":{"type":"boolean"},"source":{"enum":["event-log","live-projection","turn-snapshot","attempt-receipts"],"type":"string"},"spans":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnTimingSpan"},"maxItems":256,"type":"array"},"status":{"enum":["running","done","error","aborted"],"type":"string"},"statusDroppedCount":{"maximum":2147483647,"minimum":0,"type":"integer"},"statusHistory":{"items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnTimingStatusEntry"},"maxItems":128,"type":"array"},"summary":{"$ref":"#/components/schemas/ConversationSyncV3_TurnTimingSummary"},"tEnd":{"oneOf":[{"maximum":9007199254740991,"minimum":0,"type":"integer"},{"type":"null"}]},"tStart":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"taskId":{"maxLength":256,"type":"string"},"totalMs":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"version":{"const":1}},"required":["version","taskId"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnToolDisplayMetadata",
        json: r####"{"additionalProperties":true,"properties":{"tabTitle":{"description":"Display-only observed page title for browser JavaScript, scoped to the execution owner/device and recorded before code runs; never a raw tab ID.","maxLength":240,"type":"string"}},"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnToolEditOutcome",
        json: r####"{"additionalProperties":false,"properties":{"body":{"type":"string"},"index":{"minimum":0,"type":"integer"},"kind":{"maxLength":64,"type":"string"},"message":{"type":"string"},"ok":{"type":"boolean"},"operation":{"maxLength":64,"type":"string"},"path":{"type":"string"}},"required":["index","ok"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnToolRejection",
        json: r####"{"additionalProperties":true,"properties":{"attempted":{"maxLength":256,"type":"string"},"kind":{"maxLength":128,"minLength":1,"type":"string"},"reason":{"maxLength":4096,"type":"string"},"retryable":{"type":"boolean"},"suggestions":{"items":{"maxLength":256,"type":"string"},"maxItems":16,"type":"array"},"tool":{"maxLength":256,"type":"string"}},"required":["kind"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnToolResult",
        json: r####"{"additionalProperties":true,"properties":{"_rejected":{"$ref":"#/components/schemas/ConversationSyncV3_TurnToolRejection","deprecated":true},"content":{},"rejected":{"$ref":"#/components/schemas/ConversationSyncV3_TurnToolRejection","deprecated":true},"rejection":{"$ref":"#/components/schemas/ConversationSyncV3_TurnToolRejection"},"status":{"type":"string"}},"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnToolRound",
        json: r####"{"additionalProperties":true,"properties":{"_programCallId":{"type":"string"},"_programSynthetic":{"type":"boolean"},"_rejected":{"$ref":"#/components/schemas/ConversationSyncV3_TurnToolRejection","deprecated":true},"_snapshotDocumentRefs":{"$ref":"#/components/schemas/ConversationSyncV3_SnapshotDocumentReferences","description":"Snapshot-only references for repeated, immutable request-local browser fields, including pending and running Turns. The generated browser client restores every entry from ConversationSyncSnapshot.sharedToolDocuments before TurnStore or replay patch application; live base fields are never deferred."},"_snapshotToolResult":{"$ref":"#/components/schemas/ConversationSyncV3_SnapshotToolResultReference"},"_swarmSnapshot":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject","description":"Server-hydrated settled or live swarm agent snapshot for spawn_agents rounds."},"agentId":{"description":"Legacy swarm display identity. Only unstamped historical rows infer an Inspector stream from the displaying task and agent id. New producers carry inspectorRef unchanged, including its 1-based request round and opaque invocation token.","type":"string"},"assistantContent":{"type":"string"},"attemptId":{"description":"Producing execution attempt, when present; a displaying parent must not replace it or add its own attempt to a child occurrence.","type":"string"},"attentionKind":{"description":"Stable semantic importance; live/error state is derived from status.","enum":["routine","important","interactive"],"type":"string"},"childCallIds":{"items":{"type":"string"},"maxItems":16,"type":"array"},"childToolNames":{"items":{"type":"string"},"maxItems":16,"type":"array"},"deadlineRemainingMs":{"minimum":0,"type":"number"},"deadlineTs":{"type":"number"},"editOutcomes":{"description":"Authoritative per-edit outcomes parsed server-side with closed EK_* error taxonomy.","items":{"$ref":"#/components/schemas/ConversationSyncV3_TurnToolEditOutcome"},"type":"array"},"execElapsedMs":{"minimum":0,"type":"number"},"execStartTs":{"type":"number"},"execTimingAtMs":{"minimum":0,"type":"number"},"executionEffect":{"$ref":"#/components/schemas/ConversationSyncV3_ToolExecutionEffect"},"inspectorRef":{"$ref":"#/components/schemas/ConversationSyncV3_InspectorRef"},"llmRound":{"description":"Zero-based logical model round. Root continuation advances from the retained checkpoint without a user-visible attempt split; historical execution-local rounds remain identity-scoped.","oneOf":[{"minimum":0,"type":"integer"},{"type":"null"}]},"parentToolCallId":{"description":"Presentation-only parent edge for nested or recovery calls.","maxLength":256,"type":"string"},"programBackend":{"type":"string"},"programCode":{"type":"string"},"programFingerprint":{"type":"string"},"programLimits":{"additionalProperties":true,"type":"object"},"programResult":{},"programSource":{"type":"string"},"programStats":{"additionalProperties":true,"type":"object"},"programStatus":{"type":"string"},"query":{"type":"string"},"rejection":{"$ref":"#/components/schemas/ConversationSyncV3_TurnToolRejection"},"result":{"$ref":"#/components/schemas/ConversationSyncV3_TurnToolResult"},"results":{"items":{"anyOf":[{"$ref":"#/components/schemas/ConversationSyncV3_TurnToolDisplayMetadata"},{"type":"string"},{"type":"number"},{"type":"boolean"},{"type":"array"},{"type":"null"}]},"type":"array"},"roundNum":{"description":"Tool occurrence ordinal. Root continuation allocates after its retained checkpoint; producing invocation identity remains the receipt fence. Historical execution-local counters stay readable.","minimum":0,"type":"integer"},"status":{"type":"string"},"tEnd":{"type":"number"},"tStart":{"type":"number"},"taskId":{"description":"Producing invocation task, not the task or Turn that displays delegated output. Explicit producer identity survives checkpoint, settlement and replay.","type":"string"},"thinking":{"type":"string"},"thinkingSignature":{"description":"Opaque provider replay evidence. Model requests read it from storage; refs views of terminal Turns omit it.","type":"string"},"toolArgs":{},"toolCallId":{"type":"string"},"toolContent":{},"toolModelContent":{"description":"Exact bounded model blocks; image bodies use immutable owner-scoped media references.","items":{"additionalProperties":true,"type":"object"},"maxItems":41,"type":"array"},"toolName":{"type":"string"},"toolResultEvidence":{"$ref":"#/components/schemas/ConversationSyncV3_ToolResultEvidence"}},"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnToolUseSegment",
        json: r####"{"additionalProperties":true,"properties":{"_round":{"$ref":"#/components/schemas/ConversationSyncV3_TurnToolRound"},"attemptId":{"type":"string"},"blockId":{"type":"string"},"id":{"type":"string"},"input":{},"llmRound":{"oneOf":[{"minimum":0,"type":"integer"},{"type":"null"}]},"name":{"type":"string"},"result":{"$ref":"#/components/schemas/ConversationSyncV3_TurnToolResult"},"roundNum":{"maximum":9007199254740991,"minimum":0,"type":"integer"},"roundRef":{"description":"In a refs snapshot, resolves input and result from the unique sibling TurnToolRound whose toolCallId equals this value.","type":"string"},"taskId":{"type":"string"},"type":{"const":"tool_use"}},"required":["type","blockId","id","name","result"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnTranslation",
        json: r####"{"additionalProperties":false,"properties":{"error":{},"model":{"type":"string"},"partial":{"type":"string"},"partialByRound":{"$ref":"#/components/schemas/ConversationSyncV3_JsonObject"},"sendFailure":{},"skippedReason":{"type":"string"},"status":{"enum":["pending","completed","skipped","failed"],"type":"string"},"statusKind":{"type":"string"},"statusMessage":{"type":"string"},"taskId":{"type":"string"}},"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnVideoAttachment",
        json: r####"{"additionalProperties":true,"properties":{"avg_frame_bytes":{"minimum":0,"type":"number"},"duration_s":{"minimum":0,"type":"number"},"frame_count":{"minimum":0,"type":"integer"},"frames":{"items":{},"type":"array"},"height":{"minimum":0,"type":"integer"},"name":{"type":"string"},"poster":{"type":"string"},"storyboard":{"type":"string"},"storyboard_model":{"type":"string"},"transcript":{"type":"string"},"transcript_model":{"type":"string"},"transcript_status":{"type":"string"},"video_id":{"type":"string"},"video_url":{"type":"string"},"width":{"minimum":0,"type":"integer"}},"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_TurnWakeEvent",
        json: r####"{"additionalProperties":false,"properties":{"kind":{"enum":["worker_settlement","project_report","project_question","project_message","watchdog_alert","watchdog_resume","watchdog_check","watch_event","system_event","machine_brief"],"type":"string"},"labelFallback":{"maxLength":160,"type":"string"},"labelKey":{"maxLength":128,"type":"string"},"summary":{"maxLength":1000,"type":"string"},"tone":{"enum":["success","warning","danger","info","muted"],"type":"string"}},"required":["kind","tone","labelKey","labelFallback"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_UpdateTurnRequest",
        json: r####"{"additionalProperties":false,"properties":{"expectedProjectionRevision":{"minimum":0,"type":"integer"},"projection":{"$ref":"#/components/schemas/ConversationSyncV3_TurnProjection"}},"required":["expectedProjectionRevision","projection"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Schema,
        name: "ConversationSyncV3_UsageRecoveryBudget",
        json: r####"{"additionalProperties":false,"properties":{"durationSeconds":{"default":900,"maximum":86400,"minimum":1,"type":"integer"},"maxTokens":{"default":100000,"description":"Finite renewal sized for saved input and output; a smaller explicit source cap is never increased.","maximum":9007199254740991,"minimum":1,"type":"integer"},"maxToolCalls":{"default":100,"maximum":9007199254740991,"minimum":0,"type":"integer"}},"required":["maxTokens","maxToolCalls","durationSeconds"],"type":"object"}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Response,
        name: "ProblemResponse",
        json: r####"{"description":"RFC 7807 problem details","content":{"application/problem+json":{"schema":{"$ref":"#/components/schemas/Problem"}}}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Parameter,
        name: "ConversationSyncV3_AttemptId",
        json: r####"{"in":"path","name":"attemptId","required":true,"schema":{"maxLength":128,"minLength":1,"type":"string"}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Parameter,
        name: "ConversationSyncV3_ConversationId",
        json: r####"{"in":"path","name":"conversationId","required":true,"schema":{"maxLength":256,"minLength":1,"type":"string"}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Parameter,
        name: "ConversationSyncV3_LaneId",
        json: r####"{"in":"path","name":"laneId","required":true,"schema":{"maxLength":128,"minLength":1,"type":"string"}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Parameter,
        name: "ConversationSyncV3_ProviderReplayPayload",
        json: r####"{"description":"none omits provider replay evidence the browser never renders: toolRounds[].thinkingSignature, toolRounds[]._anthropicContentBlocks, toolRounds[]._responsesItems and segments[].signature, from every Turn projection (live ones included), AttemptEvent projection, projectionPatch and related Turns, and TurnProjectionChange patch in the response. Only those keys are removed, never a list item, and an operation inside one is dropped, so a patch from a none stream applies to a none snapshot or page at the same revisions. Snapshot and history pages require segmentPayload=refs. Stored projections and model requests keep the evidence; a whole-projection edit carries the stored evidence of each round and block whose signed thinking it left unchanged. The generated browser requests none on all four reads.","in":"query","name":"providerReplayPayload","required":false,"schema":{"default":"full","enum":["full","none"],"type":"string"}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Parameter,
        name: "ConversationSyncV3_QueueId",
        json: r####"{"in":"path","name":"queueId","required":true,"schema":{"maxLength":256,"minLength":1,"type":"string"}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Parameter,
        name: "ConversationSyncV3_TurnId",
        json: r####"{"in":"path","name":"turnId","required":true,"schema":{"maxLength":128,"minLength":1,"type":"string"}}"####,
    },
    OpenApiComponent {
        category: ComponentCategory::Parameter,
        name: "ConversationSyncV3_TurnImageIndex",
        json: r####"{"in":"path","name":"imageIndex","required":true,"schema":{"maximum":19,"minimum":0,"type":"integer"}}"####,
    },
];
