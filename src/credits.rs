use serde::Deserialize;

#[derive(Deserialize, Debug)]
struct CreditsData {
    total_credits: f64,
    total_usage: f64,
}

#[derive(Deserialize, Debug)]
#[serde(untagged)]
enum CreditsResponse {
    OpenRouter { data: CreditsData },
    DeepSeek { balance_infos: Vec<BalanceInfo> },
}

#[derive(Deserialize, Debug)]
struct BalanceInfo {
    currency: String,
    total_balance: String,
}

#[derive(Default)]
pub struct Session {
    pub currency: Option<&'static str>,
    pub start_balance: f64,
    pub curr_balance: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_tokens: u64,
    pub active_context_tokens: u64,
    pub context_ratio: f64,
    pub pending_summaries: Vec<std::sync::mpsc::Receiver<crate::compaction::SummaryOutcome>>,
    pub pending_credits: Vec<std::sync::mpsc::Receiver<anyhow::Result<Credits>>>,
}

impl Session {
    fn new(start_balance: f64) -> Self {
        Self {
            currency: Some("$"),
            start_balance,
            curr_balance: start_balance,
            input_tokens: 0,
            output_tokens: 0,
            cache_tokens: 0,
            active_context_tokens: 0,
            context_ratio: 1.0,
            pending_summaries: vec![],
            pending_credits: vec![],
        }
    }

    pub fn collect_summary_usage(&mut self) {
        for index in (0..self.pending_summaries.len()).rev() {
            match self.pending_summaries[index].try_recv() {
                Ok(outcome) => {
                    if let Some(usage) = outcome.usage {
                        self.save_usage(&usage);
                    }
                    self.pending_summaries.swap_remove(index);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.pending_summaries.swap_remove(index);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        for index in (0..self.pending_credits.len()).rev() {
            match self.pending_credits[index].try_recv() {
                Ok(Ok(credits)) => {
                    self.pending_credits.swap_remove(index);
                    self.update(&credits);
                }
                Ok(Err(_)) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.pending_credits.swap_remove(index);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
    }

    pub fn fetch_credits(&mut self, gateway: &str) {
        let gateway = gateway.to_owned();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(get_credits(&gateway));
        });
        self.pending_credits.push(rx);
    }

    pub fn estimate_context(&self, tokens: u64) -> u64 {
        (tokens as f64 * self.context_ratio.max(1.0)).ceil() as u64
    }

    pub fn save_usage(&mut self, usage: &crate::responses::Usage) {
        self.save_tokens(
            usage.input_tokens,
            usage.output_tokens,
            usage.input_tokens_details.cached_tokens,
        );
        if let Some(cost) = usage.cost {
            self.save_cost(cost);
        }
    }

    pub fn save_tokens(&mut self, input: u64, output: u64, cache: u64) {
        self.input_tokens += input;
        self.output_tokens += output;
        self.cache_tokens += cache;
    }

    pub fn save_cost(&mut self, cost: f64) {
        self.curr_balance -= cost;
    }

    pub fn update(&mut self, credits: &Credits) {
        self.curr_balance = self.curr_balance.min(credits.remaining);
    }

    pub fn delta_string(&self) -> String {
        let delta = self.start_balance - self.curr_balance;
        format!("{}{:.3}", self.currency.unwrap_or("$"), delta)
    }

    pub fn remaining_string(&self) -> String {
        format!("{}{:.3}", self.currency.unwrap_or("$"), self.curr_balance)
    }
}

impl From<&Credits> for Session {
    fn from(value: &Credits) -> Self {
        Self {
            currency: Some(value.currency),
            ..Self::new(value.remaining)
        }
    }
}

#[allow(dead_code)]
pub struct Credits {
    pub currency: &'static str,
    pub balance: f64,
    pub usage: f64,
    pub remaining: f64,
}

impl Credits {
    pub fn new(balance: f64, usage: f64, remaining: f64) -> Self {
        Self {
            currency: "$",
            balance,
            usage,
            remaining,
        }
    }
}

pub fn get_credits(url: &str) -> anyhow::Result<Credits> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()?;
    let response: CreditsResponse = client.get(url).send()?.error_for_status()?.json()?;
    match response {
        CreditsResponse::OpenRouter { data } => Ok(Credits::new(
            data.total_credits,
            data.total_usage,
            data.total_credits - data.total_usage,
        )),
        CreditsResponse::DeepSeek { balance_infos } => {
            let balance = balance_infos
                .iter()
                .find(|balance| balance.currency == "USD")
                .or_else(|| {
                    balance_infos
                        .iter()
                        .find(|balance| balance.currency == "CNY")
                })
                .ok_or_else(|| anyhow::anyhow!("no USD or CNY balance in DeepSeek response"))?;
            let remaining: f64 = balance.total_balance.parse()?;
            anyhow::ensure!(remaining.is_finite(), "invalid DeepSeek balance");
            Ok(Credits {
                currency: if balance.currency == "USD" { "$" } else { "¥" },
                ..Credits::new(remaining, 0.0, remaining)
            })
        }
    }
}
