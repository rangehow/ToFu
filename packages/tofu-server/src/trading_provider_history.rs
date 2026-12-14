//! Fetch daily China-market observations through the shared outbound network.

use crate::resource_network::ResourceNetwork;
use reqwest::Url;
use serde_json::{Number, Value};
use std::{collections::BTreeMap, future::Future};
use tofu_api_contracts::generated_api_v1::{
    GetTradingProviderMarketHistoryParams as HistoryQuery, TradingAssetMarket as Market,
    TradingMarketObservation as Observation, TradingProviderMarketHistory as History,
    TradingProviderMarketHistoryPriceBasis as PriceBasis,
    TradingProviderMarketHistorySource as Source,
};
use tofu_front_host::routes::trading_provider_history::{
    ProviderHistoryError as Fault, ProviderHistoryFuture, TradingProviderHistoryPort,
};
use tofu_mcp::network::NetworkClient;
use tofu_storage_client::trading_archive::{previous_trading_date, valid_trading_date};

impl TradingProviderHistoryPort for ResourceNetwork {
    fn history(&self, owner: u64, request: HistoryQuery) -> ProviderHistoryFuture<'_> {
        Box::pin(async move {
            let network = self.client(owner).ok_or(Fault::Unavailable)?;
            let (price_basis, history) = match request.market {
                Market::Fund => {
                    let referer =
                        format!("https://fundf10.eastmoney.com/jjjz_{}.html", request.code);
                    let history =
                        fund_history(&request, |url| fetch_json(&network, url, &referer)).await?;
                    (PriceBasis::PublishedNav, history)
                }
                Market::SH | Market::SZ => {
                    let history = listed_history(&request, |url| {
                        fetch_json(&network, url, "https://quote.eastmoney.com/")
                    })
                    .await?;
                    (PriceBasis::UnadjustedClose, history)
                }
            };
            Ok(History {
                code: request.code,
                market: request.market,
                source: Source::Eastmoney,
                price_basis,
                history,
            })
        })
    }
}

async fn fetch_json(network: &NetworkClient, endpoint: Url, referer: &str) -> Result<Value, Fault> {
    let response = network
        .send(endpoint.as_str(), |client| {
            client.get(endpoint.clone()).header("referer", referer)
        })
        .await
        .map_err(|_| Fault::Unavailable)?;
    if !response.status().is_success() {
        return Err(Fault::Unavailable);
    }
    response.json().await.map_err(|_| Fault::InvalidResponse)
}

async fn listed_history<Fut>(
    request: &HistoryQuery,
    mut fetch: impl FnMut(Url) -> Fut,
) -> Result<Vec<Observation>, Fault>
where
    Fut: Future<Output = Result<Value, Fault>>,
{
    let exchange = match request.market {
        Market::SH => 1,
        Market::SZ => 0,
        Market::Fund => return Err(Fault::InvalidResponse),
    };
    let secid = format!("{exchange}.{}", request.code);
    let mut end = request.end_date.clone();
    let mut observations = BTreeMap::new();
    loop {
        let provider = Url::parse_with_params(
            "https://push2his.eastmoney.com/api/qt/stock/kline/get",
            [
                ("secid", secid.clone()),
                ("ut", "fa5fd1943c7b386f172d6893dbfba10b".into()),
                ("lmt", "5000".into()),
                ("fields1", "f1,f2,f3,f4,f5,f6".into()),
                ("fields2", "f51,f52,f53,f54,f55,f56,f57".into()),
                ("klt", "101".into()),
                ("fqt", "0".into()),
                ("beg", request.start_date.replace('-', "")),
                ("end", end.replace('-', "")),
            ],
        )
        .map_err(|_| Fault::InvalidResponse)?;
        let payload = fetch(provider).await?;
        if payload["rc"].as_u64() != Some(0) {
            return Err(Fault::InvalidResponse);
        }
        let data = payload.get("data").ok_or(Fault::InvalidResponse)?;
        if data.is_null() {
            break;
        }
        let market = data["market"]
            .as_u64()
            .or_else(|| data["market"].as_str()?.parse().ok());
        if data["code"] != request.code || market != Some(exchange) {
            return Err(Fault::InvalidResponse);
        }
        let rows = data.get("klines").ok_or(Fault::InvalidResponse)?;
        if rows.is_null() {
            break;
        }
        let mut earliest: Option<String> = None;
        for row in rows.as_array().ok_or(Fault::InvalidResponse)? {
            let row = row.as_str().ok_or(Fault::InvalidResponse)?;
            let mut fields = row.split(',');
            let date = fields.next().ok_or(Fault::InvalidResponse)?;
            check_date(date, &request.start_date, &end)?;
            let open = required_price(fields.next())?;
            let close = required_price(fields.next())?;
            if earliest.as_deref().is_none_or(|first| date < first) {
                earliest = Some(date.to_owned());
            }
            insert(
                &mut observations,
                Observation {
                    date: date.into(),
                    nav: Some(close),
                    open: Some(open),
                    acc_nav: None,
                    change_pct: None,
                },
            )?;
        }
        match earliest {
            Some(first) if first > request.start_date => {
                end = previous_trading_date(&first).ok_or(Fault::InvalidResponse)?;
            }
            _ => break,
        }
    }
    Ok(observations.into_values().collect())
}

async fn fund_history<Fut>(
    request: &HistoryQuery,
    mut fetch: impl FnMut(Url) -> Fut,
) -> Result<Vec<Observation>, Fault>
where
    Fut: Future<Output = Result<Value, Fault>>,
{
    // Eastmoney's public fund history page contract.
    const PAGE_SIZE: usize = 20;
    let mut page = 1u64;
    let mut first_total = None;
    let mut observations = BTreeMap::new();
    loop {
        let provider = Url::parse_with_params(
            "https://api.fund.eastmoney.com/f10/lsjz",
            [
                ("fundCode", request.code.as_str()),
                ("pageIndex", &page.to_string()),
                ("pageSize", &PAGE_SIZE.to_string()),
                ("startDate", &request.start_date),
                ("endDate", &request.end_date),
            ],
        )
        .map_err(|_| Fault::InvalidResponse)?;
        let payload = fetch(provider).await?;
        if payload["ErrCode"].as_i64() != Some(0) {
            return Err(Fault::InvalidResponse);
        }
        let total = payload["TotalCount"]
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
            .ok_or(Fault::InvalidResponse)?;
        if *first_total.get_or_insert(total) != total {
            return Err(Fault::InvalidResponse);
        }
        let rows = &payload["Data"]["LSJZList"];
        let expected = total
            .checked_sub(observations.len())
            .ok_or(Fault::InvalidResponse)?
            .min(PAGE_SIZE);
        if expected == 0 && rows.is_null() {
            break;
        }
        let rows = rows
            .as_array()
            .filter(|rows| rows.len() == expected)
            .ok_or(Fault::InvalidResponse)?;
        for row in rows {
            let date = row["FSRQ"].as_str().ok_or(Fault::InvalidResponse)?;
            check_date(date, &request.start_date, &request.end_date)?;
            let nav = required_price(row["DWJZ"].as_str())?;
            let acc_nav = optional_number(&row["LJJZ"])?;
            let change_pct = optional_number(&row["JZZZL"])?;
            insert(
                &mut observations,
                Observation {
                    date: date.into(),
                    nav: Some(nav),
                    open: None,
                    acc_nav,
                    change_pct,
                },
            )?;
        }
        if observations.len() == total {
            break;
        }
        page = page.checked_add(1).ok_or(Fault::InvalidResponse)?;
    }
    Ok(observations.into_values().collect())
}

fn check_date(date: &str, start: &str, end: &str) -> Result<(), Fault> {
    if !valid_trading_date(date) || date < start || date > end {
        return Err(Fault::InvalidResponse);
    }
    Ok(())
}

fn required_price(value: Option<&str>) -> Result<Number, Fault> {
    value
        .and_then(|text| text.parse::<f64>().ok())
        .filter(|value| *value > 0.0)
        .and_then(Number::from_f64)
        .ok_or(Fault::InvalidResponse)
}

fn optional_number(value: &Value) -> Result<Option<Number>, Fault> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) if text.trim().is_empty() => Ok(None),
        Value::String(text) => text
            .parse::<f64>()
            .ok()
            .and_then(Number::from_f64)
            .map(Some)
            .ok_or(Fault::InvalidResponse),
        Value::Number(value) => Ok(Some(value.clone())),
        _ => Err(Fault::InvalidResponse),
    }
}

fn insert(
    observations: &mut BTreeMap<String, Observation>,
    observation: Observation,
) -> Result<(), Fault> {
    if observations
        .insert(observation.date.clone(), observation)
        .is_some()
    {
        return Err(Fault::InvalidResponse);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{collections::VecDeque, future::ready};

    #[tokio::test]
    async fn older_listed_pages_seek_before_the_first_returned_date_and_keep_raw_open() {
        let query = HistoryQuery {
            code: "600519".into(),
            market: Market::SH,
            start_date: "2024-02-29".into(),
            end_date: "2024-03-04".into(),
        };
        let mut pages = VecDeque::from([
            json!({"rc":0,"data":{"code":"600519","market":1,"klines":["2024-03-01,12,13","2024-03-04,14,15"]}}),
            json!({"rc":0,"data":{"code":"600519","market":"1","klines":["2024-02-29,10,11"]}}),
        ]);
        let mut requests = Vec::new();
        let observed = listed_history(&query, |url| {
            requests.push(url);
            ready(pages.pop_front().ok_or(Fault::Unavailable))
        })
        .await
        .unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1]
                .query_pairs()
                .find(|(key, _)| key == "end")
                .unwrap()
                .1,
            "20240229"
        );
        assert_eq!(
            requests[0]
                .query_pairs()
                .find(|(key, _)| key == "fqt")
                .unwrap()
                .1,
            "0"
        );
        assert_eq!(
            observed
                .iter()
                .map(|row| row.date.as_str())
                .collect::<Vec<_>>(),
            ["2024-02-29", "2024-03-01", "2024-03-04",]
        );
        assert_eq!(observed[0].open.as_ref().unwrap().as_f64(), Some(10.0));
        assert_eq!(observed[0].nav.as_ref().unwrap().as_f64(), Some(11.0));
        assert!(matches!(
            listed_history(&query, |_| ready(Ok(
                json!({"rc":0,"data":{"code":"600519","market":0,"klines":[]}})
            )))
            .await,
            Err(Fault::InvalidResponse)
        ));
    }

    #[tokio::test]
    async fn fund_pages_keep_published_nav_and_refuse_changed_or_short_page_totals() {
        let query = HistoryQuery {
            code: "000001".into(),
            market: Market::Fund,
            start_date: "2024-01-01".into(),
            end_date: "2024-01-31".into(),
        };
        let row = |day| json!({"FSRQ":format!("2024-01-{day:02}"),"DWJZ":"1.5","LJJZ":"1.8","JZZZL":"-0.5"});
        let page = |total, rows| json!({"ErrCode":0,"TotalCount":total,"Data":{"LSJZList":rows}});
        let older = row(1);
        let head = page(21, (2..=21).rev().map(row).collect::<Vec<_>>());
        let mut pages = VecDeque::from([head.clone(), page(21, vec![older.clone()])]);
        let mut requests = Vec::new();
        let observed = fund_history(&query, |url| {
            requests.push(url);
            ready(pages.pop_front().ok_or(Fault::Unavailable))
        })
        .await
        .unwrap();
        assert_eq!(
            requests[1]
                .query_pairs()
                .find(|(key, _)| key == "pageIndex")
                .unwrap()
                .1,
            "2"
        );
        assert_eq!(observed.len(), 21);
        assert_eq!(observed[0].date, "2024-01-01");
        assert_eq!(
            observed[0].change_pct.as_ref().unwrap().as_f64(),
            Some(-0.5)
        );
        assert!(observed.iter().all(|row| row.open.is_none()));
        for bad in [
            page(22, vec![older]),
            page(21, vec![]),
            page(21, vec![row(2)]),
        ] {
            let mut pages = VecDeque::from([head.clone(), bad]);
            assert!(matches!(
                fund_history(&query, |_| ready(
                    pages.pop_front().ok_or(Fault::Unavailable)
                ))
                .await,
                Err(Fault::InvalidResponse)
            ));
        }
    }
}
