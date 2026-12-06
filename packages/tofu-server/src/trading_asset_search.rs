//! Eastmoney's public security and fund catalogues over the shared network.

use crate::resource_network::ResourceNetwork;
use reqwest::Url;
use serde_json::Value;
use std::{collections::HashSet, time::Duration};
use tofu_contracts::generated_api_v1::{
    TradingAssetMatch as Asset, TradingAssetMatchMarket as Market, TradingAssetSearch,
    TradingAssetSearchUnavailableSourcesItem as Source,
};
use tofu_front_host::routes::trading_asset_search::{
    AssetSearchFuture, AssetSearchUnavailable, TradingAssetSearchPort,
};
use tofu_mcp::network::NetworkClient;

// The exchange request and merged response retain the public catalogue's
// previous pagination contract.
const LISTED_RESULTS: &str = "20";
const MAX_RESULTS: usize = 30;
const CATALOGUE_DEADLINE: Duration = Duration::from_secs(3);
const EXCHANGE_SEARCH_KEY: &str = "D43BF722C8E33BDC906FB84D85E326E8";

impl TradingAssetSearchPort for ResourceNetwork {
    fn search<'a>(&'a self, owner: u64, term: &'a str) -> AssetSearchFuture<'a> {
        Box::pin(async move {
            let client = self.client(owner).ok_or(AssetSearchUnavailable)?;
            let (listed, funds) = tokio::join!(
                request(&client, Source::Listed, term),
                request(&client, Source::Funds, term)
            );
            merge(listed, funds)
        })
    }
}

fn endpoint(source: Source, term: &str) -> Url {
    let (base, params): (&str, &[(&str, &str)]) = match source {
        Source::Listed => (
            "https://searchapi.eastmoney.com/api/suggest/get",
            &[
                ("input", term),
                ("type", "14"),
                ("token", EXCHANGE_SEARCH_KEY),
                ("count", LISTED_RESULTS),
            ][..],
        ),
        Source::Funds => (
            "https://fundsuggest.eastmoney.com/FundSearch/api/FundSearchAPI.ashx",
            &[("callback", ""), ("m", "1"), ("key", term)],
        ),
    };
    Url::parse_with_params(base, params).expect("static market catalogue endpoint")
}

async fn request(client: &NetworkClient, source: Source, term: &str) -> Option<Vec<Asset>> {
    let endpoint = endpoint(source, term);
    let response = client
        .send(endpoint.as_str(), |client| {
            client.get(endpoint.clone()).timeout(CATALOGUE_DEADLINE)
        })
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    parse(source, &response.text().await.ok()?)
}

fn parse(source: Source, text: &str) -> Option<Vec<Asset>> {
    let text = text.trim();
    let body = text
        .strip_prefix('(')
        .and_then(|text| text.strip_suffix(')'))
        .unwrap_or(text);
    let value: Value = serde_json::from_str(body).ok()?;
    let (data, decode): (&Value, fn(&Value) -> Option<Asset>) = match source {
        Source::Listed => (value.get("QuotationCodeTable")?.get("Data")?, listed_asset),
        Source::Funds if value["ErrCode"].as_i64() == Some(0) => (value.get("Datas")?, fund_asset),
        Source::Funds => return None,
    };
    if data.is_null() {
        return Some(Vec::new());
    }
    Some(data.as_array()?.iter().filter_map(decode).collect())
}

fn listed_asset(value: &Value) -> Option<Asset> {
    let code = security_code(&value["Code"])?;
    let name = asset_name(&value["Name"])?;
    let listed_market = |raw: &Value| match (raw.as_str(), raw.as_u64()) {
        (Some("1"), _) | (_, Some(1)) => Some(Market::SH),
        (Some("0"), _) | (_, Some(0)) => Some(Market::SZ),
        _ => None,
    };
    let market = match value
        .get("MktNum")
        .filter(|value| !value.is_null() && value.as_str() != Some(""))
    {
        Some(raw) => listed_market(raw)?,
        None => listed_market(&value["Mkt"])?,
    };
    let security_type = value["SecurityTypeName"]
        .as_str()
        .unwrap_or_default()
        .trim();
    let class = value["Classify"].as_str().unwrap_or_default();
    if matches!(class, "Index" | "BK" | "BStock") {
        return None;
    }
    let category = if name.to_ascii_uppercase().contains("ETF")
        || security_type.to_ascii_uppercase().contains("ETF")
        || matches!(&code[..2], "51" | "56" | "58" | "15" | "16")
    {
        "ETF"
    } else if class == "AStock" || matches!(security_type, "沪A" | "深A" | "A股") {
        "股票"
    } else if matches!(&code[..2], "11" | "12") {
        "债券"
    } else if !security_type.is_empty() {
        security_type
    } else {
        return None;
    };
    Some(Asset {
        code: code.into(),
        name: name.into(),
        market,
        r#type: category.into(),
    })
}

fn fund_asset(value: &Value) -> Option<Asset> {
    // This provider returns equities and indices alongside funds for common
    // six-digit queries. 700 is its catalogue code for open-end funds.
    if value["CATEGORY"].as_i64() != Some(700) && value["CATEGORY"].as_str() != Some("700") {
        return None;
    }
    Some(Asset {
        code: security_code(&value["CODE"])?.into(),
        name: asset_name(&value["NAME"])?.into(),
        market: Market::Fund,
        r#type: asset_name(&value["FundBaseInfo"]["FTYPE"])
            .unwrap_or("基金")
            .into(),
    })
}

fn security_code(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|code| code.len() == 6 && code.bytes().all(|byte| byte.is_ascii_digit()))
}

fn asset_name(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|name| !name.is_empty() && !name.chars().any(char::is_control))
}

fn merge(
    listed: Option<Vec<Asset>>,
    funds: Option<Vec<Asset>>,
) -> Result<TradingAssetSearch, AssetSearchUnavailable> {
    if listed.is_none() && funds.is_none() {
        return Err(AssetSearchUnavailable);
    }
    let mut unavailable_sources = Vec::new();
    let mut results = Vec::new();
    let mut seen = HashSet::new();
    for (source, catalogue) in [(Source::Listed, listed), (Source::Funds, funds)] {
        if let Some(assets) = catalogue {
            for asset in assets {
                if results.len() == MAX_RESULTS {
                    break;
                }
                if seen.insert((asset.market, asset.code.clone())) {
                    results.push(asset);
                }
            }
        } else {
            unavailable_sources.push(source);
        }
    }
    Ok(TradingAssetSearch {
        results,
        unavailable_sources,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalogues_keep_venue_identity_and_drop_cross_market_suggestions() {
        let listed = parse(
            Source::Listed,
            r#"{"QuotationCodeTable":{"Data":[
            {"Code":"000001","Name":"平安银行","MktNum":"0","Classify":"AStock","SecurityTypeName":"深A"},
            {"Code":"000001","Name":"上证指数","MktNum":"1","Classify":"Index"},
            {"Code":"000001","Name":"重复证券","MktNum":"0","Classify":"AStock","SecurityTypeName":"深A"},
            {"Code":"00700","Name":"腾讯控股","MktNum":"116","Classify":"HK"}
        ]}}"#,
        );
        let funds = parse(
            Source::Funds,
            r#"({"ErrCode":0,"Datas":[
            {"CODE":"000001","NAME":"华夏成长混合","CATEGORY":700,"FundBaseInfo":{"FTYPE":"混合型"}},
            {"CODE":"000001","NAME":"平安银行","CATEGORY":150},
            {"CODE":"000001","NAME":"上证指数","CATEGORY":600}
        ]})"#,
        );
        let results = merge(listed, funds).unwrap().results;
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].market, Market::SZ);
        assert_eq!(results[0].name, "平安银行");
        assert_eq!(results[1].market, Market::Fund);
        assert_eq!(results[1].r#type, "混合型");
        assert_eq!(results[0].code, results[1].code);
    }

    #[test]
    fn catalogues_report_partial_failure_and_encode_exact_user_input() {
        assert!(merge(None, None).is_err());
        let empty = parse(Source::Listed, r#"{"QuotationCodeTable":{"Data":null}}"#);
        let failure = parse(Source::Funds, r#"{"ErrCode":7,"Datas":null}"#);
        let partial = merge(empty, failure).unwrap();
        assert!(partial.results.is_empty());
        assert_eq!(partial.unavailable_sources, [Source::Funds]);
        assert!(parse(Source::Listed, r#"{"error":"missing catalogue"}"#).is_none());
        let url = endpoint(Source::Listed, "基金&count=512");
        assert_eq!(url.host_str(), Some("searchapi.eastmoney.com"));
        assert_eq!(
            url.query_pairs().find(|(key, _)| key == "input").unwrap().1,
            "基金&count=512"
        );
        assert_eq!(
            url.query_pairs().filter(|(key, _)| key == "count").count(),
            1
        );
    }
}
