//! 股市模块（Module::Stock）——首发功能：黄金行情。
//!
//! 数据源（免 Key）：
//!   · 主源 新浪财经 `https://hq.sinajs.cn/list=hf_XAU,fx_susdcny`
//!       - hf_XAU      = 伦敦金现货（美元/盎司）
//!       - fx_susdcny  = 在岸人民币（USD/CNY）
//!     请求需带 `Referer: https://finance.sina.com.cn`，否则返回空。
//!   · 备源 `https://api.gold-api.com/price/XAU`（仅美元金价；汇率沿用缓存/默认）
//!   · 走势   新浪今日分时线 `GlobalFuturesService.getGlobalFuturesMinLine?symbol=XAU`（每分钟一个价，作当天实时走势曲线）。
//!
//! 设计原则：所有数值都来自真实行情，绝不编造；拉取失败时沿用上次缓存并在界面
//! 明确标注「离线 / 缓存价」，符合 WinIsle「不糊弄」的根本要求。

use eframe::egui;
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 1 金衡盎司 = 31.1035 克
const TROY_OZ_G: f64 = 31.1035;
/// 完全无汇率且无缓存时的兜底（极少用到）
const DEFAULT_FX: f64 = 7.0;
/// 行情刷新节拍：5s
pub const REFRESH_SECS: u64 = 1;
/// 今日分时线刷新节拍：30s
const SERIES_REFRESH_SECS: u64 = 30;
/// 日K历史刷新节拍：60s（日线只在收盘后变化，盘中只为更新当日那根）
const DAILY_REFRESH_SECS: u64 = 60;
/// 日K 最多显示多少根蜡烛
const KLINE_BARS: usize = 70;
/// 多日走势（2日/5日）分钟级历史K线刷新节拍：120s
const MD_REFRESH_SECS: u64 = 120;
/// 多日走势拉取根数（15 分钟/根，700 根≈7.3 天）
const MD_KLINES: usize = 700;

// ============================ 数据模型 ============================

#[derive(Clone)]
pub struct Quote {
    pub price_usd: f64,   // 现价 美元/盎司
    pub prev_close: f64,  // 昨收 美元/盎司（涨跌基准）
    pub open: f64,        // 今开 美元/盎司
    pub high: f64,        // 最高 美元/盎司
    pub low: f64,         // 最低 美元/盎司
    pub fx: f64,          // USD/CNY
    pub time: String,     // HH:MM:SS
    pub date: String,     // YYYY-MM-DD
}

impl Quote {
    pub fn change_usd(&self) -> f64 {
        self.price_usd - self.prev_close
    }
    pub fn change_pct(&self) -> f64 {
        if self.prev_close > 0.0 {
            self.change_usd() / self.prev_close * 100.0
        } else {
            0.0
        }
    }
    pub fn usd_g(&self) -> f64 {
        self.price_usd / TROY_OZ_G
    }
    pub fn cny_g(&self) -> f64 {
        self.usd_g() * self.fx
    }
    pub fn cny_oz(&self) -> f64 {
        self.price_usd * self.fx
    }
    /// 人民币口径的每克涨跌额
    pub fn cny_change_g(&self) -> f64 {
        self.change_usd() / TROY_OZ_G * self.fx
    }
    /// 昨收折算人民币每克
    pub fn prev_cny_g(&self) -> f64 {
        self.prev_close / TROY_OZ_G * self.fx
    }
}

/// 一根日线（美元/盎司），来自新浪日K历史。
#[derive(Clone)]
pub struct DailyBar {
    pub date: String,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
}

// ============================ 缓存 ============================

fn cache_path() -> std::path::PathBuf {
    crate::paths::file("stock.json")
}

fn load_cache() -> Option<Quote> {
    let text = std::fs::read_to_string(cache_path()).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let g = |k: &str| v.get(k).and_then(|x| x.as_f64());
    let price = g("price_usd")?;
    Some(Quote {
        price_usd: price,
        prev_close: g("prev_close").unwrap_or(price),
        open: g("open").unwrap_or(price),
        high: g("high").unwrap_or(price),
        low: g("low").unwrap_or(price),
        fx: g("fx").unwrap_or(DEFAULT_FX),
        time: v.get("time").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        date: v.get("date").and_then(|x| x.as_str()).unwrap_or("").to_string(),
    })
}

fn save_cache(q: &Quote) {
    let j = serde_json::json!({
        "price_usd": q.price_usd,
        "prev_close": q.prev_close,
        "open": q.open,
        "high": q.high,
        "low": q.low,
        "fx": q.fx,
        "time": q.time,
        "date": q.date,
    });
    let _ = std::fs::write(cache_path(), j.to_string());
}

// ============================ 拉取 ============================

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(6))
        .timeout_read(Duration::from_secs(10))
        .build()
}

fn get_text(url: &str, referer: Option<&str>) -> Result<String, String> {
    let mut req = agent()
        .get(url)
        .set("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) WinIsle-Stock");
    if let Some(r) = referer {
        req = req.set("Referer", r);
    }
    match req.call() {
        Ok(resp) => resp.into_string().map_err(|e| format!("读取响应失败: {e}")),
        Err(e) => Err(format!("网络请求失败: {e}")),
    }
}

fn fld(v: &[&str], i: usize) -> Option<f64> {
    v.get(i).and_then(|s| s.trim().parse::<f64>().ok())
}

/// 解析新浪 hf_XAU + fx_susdcny 响应。
fn parse_sina(body: &str, cached: Option<&Quote>) -> Result<Quote, String> {
    let mut xau: Option<Vec<&str>> = None;
    let mut fx: Option<Vec<&str>> = None;
    for line in body.lines() {
        let Some(eq) = line.find('=') else { continue };
        let key = &line[..eq];
        let val = line[eq + 1..].trim().trim_end_matches(';').trim().trim_matches('"');
        if val.is_empty() {
            continue;
        }
        if key.contains("hf_XAU") {
            xau = Some(val.split(',').collect());
        } else if key.contains("fx_susdcny") {
            fx = Some(val.split(',').collect());
        }
    }
    let x = xau.ok_or_else(|| "未取到伦敦金行情(hf_XAU)".to_string())?;
    // hf_ 字段：0 现价 / 1 昨结算 / 2 买价 / 3 卖价 / 4 最高 / 5 最低 / 6 时间 / 7 昨收 / 8 今开
    let price = fld(&x, 0).ok_or_else(|| "伦敦金现价解析失败".to_string())?;
    if !(price.is_finite() && price > 0.0) {
        return Err("伦敦金现价异常".into());
    }
    let prev_close = fld(&x, 7).or_else(|| fld(&x, 1)).filter(|v| *v > 0.0).unwrap_or(price);
    let open = fld(&x, 8).filter(|v| *v > 0.0).unwrap_or(price);
    let high = fld(&x, 4).filter(|v| *v > 0.0).unwrap_or(price);
    let low = fld(&x, 5).filter(|v| *v > 0.0).unwrap_or(price);
    let time = x.get(6).map(|s| s.trim().to_string()).unwrap_or_default();
    let date = x.get(12).map(|s| s.trim().to_string()).unwrap_or_default();

    // fx_susdcny：优先 [8]，回退 [2]/[1]
    let fx_rate = fx
        .as_ref()
        .and_then(|f| fld(f, 8).or_else(|| fld(f, 2)).or_else(|| fld(f, 1)))
        .filter(|v| *v > 1.0 && *v < 20.0)
        .or_else(|| cached.map(|c| c.fx))
        .unwrap_or(DEFAULT_FX);

    Ok(Quote { price_usd: price, prev_close, open, high, low, fx: fx_rate, time, date })
}

/// 备源：gold-api（只有美元金价）。
fn fetch_fallback(cached: Option<&Quote>) -> Result<Quote, String> {
    let body = get_text("https://api.gold-api.com/price/XAU", None)?;
    let v: serde_json::Value = serde_json::from_str(&body).map_err(|e| format!("备源解析失败: {e}"))?;
    let price = v.get("price").and_then(|x| x.as_f64()).ok_or_else(|| "备源无价格".to_string())?;
    if !(price.is_finite() && price > 0.0) {
        return Err("备源价格异常".into());
    }
    let base = cached.cloned();
    Ok(Quote {
        price_usd: price,
        prev_close: base.as_ref().map(|c| c.prev_close).filter(|v| *v > 0.0).unwrap_or(price),
        open: base.as_ref().map(|c| c.open).filter(|v| *v > 0.0).unwrap_or(price),
        high: base.as_ref().map(|c| c.high).filter(|v| *v > 0.0).unwrap_or(price),
        low: base.as_ref().map(|c| c.low).filter(|v| *v > 0.0).unwrap_or(price),
        fx: base.as_ref().map(|c| c.fx).unwrap_or(DEFAULT_FX),
        time: base.as_ref().map(|c| c.time.clone()).unwrap_or_default(),
        date: base.as_ref().map(|c| c.date.clone()).unwrap_or_default(),
    })
}

/// 拉取一条行情（主源 → 备源）。
pub fn fetch_quote(cached: Option<Quote>) -> Result<Quote, String> {
    match get_text("https://hq.sinajs.cn/list=hf_XAU,fx_susdcny", Some("https://finance.sina.com.cn")) {
        Ok(body) => parse_sina(&body, cached.as_ref()).or_else(|e| {
            fetch_fallback(cached.as_ref()).map_err(|e2| format!("{e}；备源也失败：{e2}"))
        }),
        Err(e) => fetch_fallback(cached.as_ref()).map_err(|e2| format!("{e}；备源也失败：{e2}")),
    }
}

/// 拉取今日分时线（每分钟价格，美元/盎司）——用于「当天实时走势」曲线。
/// 数据源：新浪 GlobalFuturesService.getGlobalFuturesMinLine?symbol=XAU → {"minLine_1d":[[...],...]}
/// 行格式：首行 10 字段（价格在 [5]）；其余行 6 字段（时间 [0]、价格 [1]）。
pub fn fetch_intraday() -> Result<Vec<f32>, String> {
    let body = get_text(
        "https://stock2.finance.sina.com.cn/futures/api/jsonp.php/var%20t=/GlobalFuturesService.getGlobalFuturesMinLine?symbol=XAU",
        Some("https://finance.sina.com.cn"),
    )?;
    // JSONP 外壳：var t=({...});
    let lp = body.find("var t=(").ok_or_else(|| "分时数据格式异常".to_string())?;
    let start = body[lp..].find('{').map(|i| lp + i).ok_or_else(|| "分时数据格式异常".to_string())?;
    let end = body.rfind('}').ok_or_else(|| "分时数据格式异常".to_string())?;
    if end <= start {
        return Err("分时数据为空".into());
    }
    let v: serde_json::Value =
        serde_json::from_str(&body[start..=end]).map_err(|e| format!("分时解析失败: {e}"))?;
    let arr = v
        .get("minLine_1d")
        .and_then(|x| x.as_array())
        .ok_or_else(|| "分时数据缺失".to_string())?;
    let mut out: Vec<f32> = Vec::with_capacity(arr.len());
    for it in arr {
        let Some(row) = it.as_array() else { continue };
        let pidx = if row.len() >= 10 { 5 } else { 1 };
        let price = row
            .get(pidx)
            .and_then(|x| x.as_str())
            .and_then(|s| s.trim().parse::<f32>().ok());
        if let Some(p) = price {
            if p.is_finite() && p > 0.0 {
                out.push(p);
            }
        }
    }
    if out.len() < 2 {
        return Err("分时无有效数据".into());
    }
    Ok(out)
}

/// 拉取日K历史（日线 OHLC，美元/盎司）。数据源：
/// 新浪 `GlobalFuturesService.getGlobalFuturesDailyKLine?symbol=XAU`
/// 返回 JSONP：/*...*/ var t=([{"date":"2006-12-11","open":"624.550","high":"630.760","low":"623.350","close":"630.450",...}, ...]);
pub fn fetch_daily() -> Result<Vec<DailyBar>, String> {
    let body = get_text(
        "https://stock2.finance.sina.com.cn/futures/api/jsonp.php/var%20t=/GlobalFuturesService.getGlobalFuturesDailyKLine?symbol=XAU",
        Some("https://finance.sina.com.cn"),
    )?;
    let start = body.find('[').ok_or_else(|| "日K数据格式异常".to_string())?;
    let end = body.rfind(']').ok_or_else(|| "日K数据格式异常".to_string())?;
    if end <= start {
        return Err("日K数据为空".into());
    }
    let v: serde_json::Value =
        serde_json::from_str(&body[start..=end]).map_err(|e| format!("日K解析失败: {e}"))?;
    let arr = v.as_array().ok_or_else(|| "日K数据缺失".to_string())?;
    let mut out: Vec<DailyBar> = Vec::with_capacity(240);
    for it in arr {
        let date = it.get("date").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let num = |k: &str| it.get(k).and_then(|x| x.as_str()).and_then(|s| s.trim().parse::<f64>().ok());
        let (Some(o), Some(h), Some(l), Some(c)) = (num("open"), num("high"), num("low"), num("close")) else {
            continue;
        };
        if c.is_finite() && c > 0.0 {
            out.push(DailyBar { date, open: o, high: h, low: l, close: c });
        }
    }
    if out.len() < 2 {
        return Err("日K无有效数据".into());
    }
    // 保留全部历史日线（接口约 20 年、数千根；每根仅数十字节，内存可忽略），
    // 让日K可以拖动查看更早年份；绘制时只按当前视窗取子切片，不影响性能。
    Ok(out)
}

// ============================ 多日走势（分钟级K线） ============================

fn get_text_ua(url: &str) -> Result<String, String> {
    let req = agent().get(url).set(
        "User-Agent",
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36",
    );
    match req.call() {
        Ok(resp) => resp.into_string().map_err(|e| format!("读取响应失败: {e}")),
        Err(e) => Err(format!("网络请求失败: {e}")),
    }
}

fn parse_binance_klines(body: &str) -> Result<Vec<(i64, f64)>, String> {
    let v: serde_json::Value = serde_json::from_str(body).map_err(|e| format!("多日K线解析失败: {e}"))?;
    let arr = v.as_array().ok_or_else(|| "多日K线数据缺失".to_string())?;
    let mut out: Vec<(i64, f64)> = Vec::with_capacity(arr.len());
    for it in arr {
        let Some(row) = it.as_array() else { continue };
        let ts = row
            .get(0)
            .and_then(|x| x.as_i64())
            .or_else(|| row.get(0).and_then(|x| x.as_f64()).map(|f| f as i64));
        let close = row
            .get(4)
            .and_then(|x| x.as_str())
            .and_then(|s| s.trim().parse::<f64>().ok())
            .or_else(|| row.get(4).and_then(|x| x.as_f64()));
        if let (Some(t), Some(c)) = (ts, close) {
            if c.is_finite() && c > 0.0 {
                out.push((t, c));
            }
        }
    }
    Ok(out)
}

/// 拉取多日连续走势用的分钟级历史K线（15 分钟/根）。
/// 数据源：Binance 公共行情镜像 data-api.binance.vision（PAXGUSDT=黄金代币，≈现货金价）。
/// 新浪只提供“今日”分时、拿不到历史日内分钟，故多日连续曲线改用此源，并在绘制时校准到现货价。
pub fn fetch_md_kline() -> Result<Vec<(i64, f64)>, String> {
    let urls = [
        format!("https://data-api.binance.vision/api/v3/klines?symbol=PAXGUSDT&interval=15m&limit={MD_KLINES}"),
        format!("https://api.binance.com/api/v3/klines?symbol=PAXGUSDT&interval=15m&limit={MD_KLINES}"),
    ];
    let mut last_err = String::from("多日K线获取失败");
    for url in urls.iter() {
        match get_text_ua(url) {
            Ok(body) => match parse_binance_klines(&body) {
                Ok(v) if v.len() >= 2 => return Ok(v),
                Ok(_) => last_err = "多日K线数据为空".into(),
                Err(e) => last_err = e,
            },
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

// ============================ 状态 ============================

pub struct Stock {
    pub data: Option<Quote>,
    /// 0 = 人民币（默认），1 = 美元
    pub ccy: u8,
    rx: Option<Receiver<Result<Quote, String>>>,
    inflight: bool,
    last_fetch: Instant,
    err: Option<String>,
    notice: String,
    notice_err: bool,
    notice_until: Option<Instant>,
    fetch_label: String,
    /// 今日分时价（美元/盎司，每分钟一个点），用于当天实时走势曲线
    series: Vec<f32>,
    series_rx: Option<Receiver<Result<Vec<f32>, String>>>,
    series_inflight: bool,
    series_at: Instant,
    /// 日线历史（美元/盎司），用于 2日/5日 走势与日K蜡烛
    daily: Vec<DailyBar>,
    daily_rx: Option<Receiver<Result<Vec<DailyBar>, String>>>,
    daily_inflight: bool,
    daily_at: Instant,
    /// 多日连续走势用的分钟级K线：各根收盘价（PAXG/USD）+ 毫秒时间戳
    md: Vec<(i64, f64)>,
    md_rx: Option<Receiver<Result<Vec<(i64, f64)>, String>>>,
    md_inflight: bool,
    md_at: Instant,
    /// 日K 视图：可见蜡烛根数（滚轮缩放）
    k_view: usize,
    /// 日K 视图：右端索引（浮点，拖动平移；<0 表示跟随最新）
    k_right: f32,
    /// 上次查看的周期，用于切换周期时重置视窗窗口
    prev_period: u8,
    /// 走势周期：0=今日分时 / 1=2日 / 2=5日 / 3=日K / 4=月K / 5=年K
    pub period: u8,
    // 大价格 / 涨跌额“数字滚动 + 变化闪色”动画状态
    disp_amt: f64,
    disp_chg: f64,
    disp_ccy: u8,
    disp_init: bool,
}

impl Stock {
    pub fn new() -> Self {
        let data = load_cache();
        let last_fetch = Instant::now() - Duration::from_secs(3600); // 首帧立即触发拉取
        Self {
            data,
            ccy: std::env::var("WINISLE_STOCK_CCY").ok().and_then(|s| s.parse().ok()).unwrap_or(0),
            rx: None,
            inflight: false,
            last_fetch,
            err: None,
            notice: String::new(),
            notice_err: false,
            notice_until: None,
            fetch_label: String::new(),
            series: Vec::new(),
            series_rx: None,
            series_inflight: false,
            series_at: Instant::now() - Duration::from_secs(SERIES_REFRESH_SECS + 1),
            daily: Vec::new(),
            daily_rx: None,
            daily_inflight: false,
            daily_at: Instant::now() - Duration::from_secs(DAILY_REFRESH_SECS + 1),
            md: Vec::new(),
            md_rx: None,
            md_inflight: false,
            md_at: Instant::now() - Duration::from_secs(MD_REFRESH_SECS + 1),
            k_view: std::env::var("WINISLE_STOCK_KVIEW").ok().and_then(|s| s.parse().ok()).unwrap_or(KLINE_BARS),
            k_right: std::env::var("WINISLE_STOCK_KRIGHT").ok().and_then(|s| s.parse().ok()).unwrap_or(-1.0),
            prev_period: 0,
            period: std::env::var("WINISLE_STOCK_PERIOD").ok().and_then(|s| s.parse().ok()).unwrap_or(0),
            disp_amt: 0.0,
            disp_chg: 0.0,
            disp_ccy: 0,
            disp_init: false,
        }
    }

    fn start_fetch(&mut self) {
        if self.inflight {
            return;
        }
        self.inflight = true;
        self.err = None;
        let (tx, rx) = std::sync::mpsc::channel();
        let cached = self.data.clone();
        std::thread::spawn(move || {
            let _ = tx.send(fetch_quote(cached));
        });
        self.rx = Some(rx);
    }

    fn start_series(&mut self) {
        if self.series_inflight {
            return;
        }
        self.series_inflight = true;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(fetch_intraday());
        });
        self.series_rx = Some(rx);
    }

    fn start_daily(&mut self) {
        if self.daily_inflight {
            return;
        }
        self.daily_inflight = true;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(fetch_daily());
        });
        self.daily_rx = Some(rx);
    }

    fn start_md(&mut self) {
        if self.md_inflight {
            return;
        }
        self.md_inflight = true;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(fetch_md_kline());
        });
        self.md_rx = Some(rx);
    }

    /// 每帧由主循环调用（与 poll_weather 同型）：收结果 + 按节拍触发刷新。
    pub fn poll(&mut self) {
        if let Some(rx) = self.rx.as_ref() {
            if let Ok(res) = rx.try_recv() {
                self.rx = None;
                self.inflight = false;
                self.last_fetch = Instant::now();
                match res {
                    Ok(q) => {
                        // 走势改为纯近30日收盘单曲线，不再把每次实时点塞进去（避免曲线杂乱）
                        save_cache(&q);
                        let lt = crate::platform::local_time();
                        self.fetch_label = format!("{:02}:{:02}", lt.wHour, lt.wMinute);
                        self.notice = "已更新".to_string();
                        self.notice_err = false;
                        self.notice_until = Some(Instant::now() + Duration::from_secs(3));
                        self.data = Some(q);
                        self.err = None;
                    }
                    Err(e) => {
                        self.err = Some(e);
                        self.notice = "更新失败".to_string();
                        self.notice_err = true;
                        self.notice_until = Some(Instant::now() + Duration::from_secs(6));
                        if self.data.is_none() {
                            self.data = load_cache();
                            if self.data.is_some() {
                                self.fetch_label = "缓存".to_string();
                            }
                        }
                    }
                }
            }
        }

        if let Some(rx) = self.series_rx.as_ref() {
            if let Ok(res) = rx.try_recv() {
                self.series_rx = None;
                self.series_inflight = false;
                self.series_at = Instant::now();
                if let Ok(s) = res {
                    // 今日分时线：直接用最新整条替换（每分钟一个点）
                    if s.len() >= 2 {
                        self.series = s;
                    }
                }
            }
        }

        if let Some(rx) = self.daily_rx.as_ref() {
            if let Ok(res) = rx.try_recv() {
                self.daily_rx = None;
                self.daily_inflight = false;
                self.daily_at = Instant::now();
                if let Ok(bars) = res {
                    if bars.len() >= 2 {
                        // 若当前视图停在最右端则跟随新数据；否则保持用户平移位置。
                        // 注意：首次加载时旧数据为空(len=0)，不能用 len-1 判断，否则会把预设的视窗位置强制拉到最右。
                        let old_len = self.daily.len();
                        let follow = self.k_right < 0.0
                            || (old_len > 0 && self.k_right >= (old_len as f32 - 1.0));
                        self.daily = bars;
                        if follow {
                            self.k_right = self.daily.len() as f32;
                        }
                    }
                }
            }
        }

        if let Some(rx) = self.md_rx.as_ref() {
            if let Ok(res) = rx.try_recv() {
                self.md_rx = None;
                self.md_inflight = false;
                self.md_at = Instant::now();
                if let Ok(k) = res {
                    if k.len() >= 2 {
                        self.md = k;
                    }
                }
            }
        }

        // 行情节拍：失败时更急促重试
        let due = if self.err.is_some() {
            Duration::from_secs(2)
        } else {
            Duration::from_secs(REFRESH_SECS)
        };
        if self.rx.is_none() && !self.inflight && self.last_fetch.elapsed() > due {
            self.start_fetch();
        }
        // 走势节拍
        if self.series_rx.is_none()
            && !self.series_inflight
            && self.series_at.elapsed() > Duration::from_secs(SERIES_REFRESH_SECS)
        {
            self.start_series();
        }
        // 日K历史节拍
        if self.daily_rx.is_none()
            && !self.daily_inflight
            && self.daily_at.elapsed() > Duration::from_secs(DAILY_REFRESH_SECS)
        {
            self.start_daily();
        }
        // 多日走势（分钟级K线）节拍
        if self.md_rx.is_none()
            && !self.md_inflight
            && self.md_at.elapsed() > Duration::from_secs(MD_REFRESH_SECS)
        {
            self.start_md();
        }
    }

    /// 「较昨日 15:00（北京时间）」参考涨跌：返回 (涨跌额 USD/oz, 涨跌幅%)。
    /// 取 15 分钟 K 线里最接近的时间点；今日未到 15:00 时用最新实时价代替。
    fn ref_1500(&self, q: &Quote) -> Option<(f64, f64)> {
        if self.md.len() < 2 {
            return None;
        }
        let last = self.md.last()?.1;
        if last <= 0.0 {
            return None;
        }
        let factor = q.price_usd / last;
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_millis() as i64;
        let secs = now_ms / 1000 + 8 * 3600;
        let days = secs.div_euclid(86400);
        let today15 = (days * 86400 + 7 * 3600) * 1000; // 北京 15:00 对应的 UTC 毫秒
        let yest15 = today15 - 86_400_000;
        let y = md_price_at(&self.md, yest15)? * factor;
        if y <= 0.0 {
            return None;
        }
        let today_val = if now_ms >= today15 {
            md_price_at(&self.md, today15).map(|v| v * factor).unwrap_or(q.price_usd)
        } else {
            q.price_usd
        };
        let d = today_val - y;
        Some((d, d / y * 100.0))
    }

    pub fn is_inflight(&self) -> bool {
        self.inflight
    }
}

// ============================ 绘制辅助 ============================

fn mix(base: [u8; 3], tint: [u8; 3], t: f32, a: u8) -> egui::Color32 {
    let l = |b: u8, x: u8| (b as f32 + (x as f32 - b as f32) * t.clamp(0.0, 1.0)) as u8;
    egui::Color32::from_rgba_unmultiplied(l(base[0], tint[0]), l(base[1], tint[1]), l(base[2], tint[2]), a)
}

fn bold(size: f32) -> egui::FontId {
    egui::FontId::new(size, egui::FontFamily::Name(Arc::from("bold")))
}
fn prop(size: f32) -> egui::FontId {
    egui::FontId::proportional(size)
}

/// 千分位格式化。
fn thousands(x: f64, dec: usize) -> String {
    let neg = x < 0.0;
    let s = format!("{:.*}", dec, x.abs());
    let (int_part, frac) = match s.split_once('.') {
        Some((i, f)) => (i.to_string(), Some(f.to_string())),
        None => (s.clone(), None),
    };
    let bytes = int_part.as_bytes();
    let mut out = String::new();
    let n = bytes.len();
    for (i, ch) in bytes.iter().enumerate() {
        if i > 0 && (n - i) % 3 == 0 {
            out.push(',');
        }
        out.push(*ch as char);
    }
    let body = match frac {
        Some(f) if dec > 0 => format!("{out}.{f}"),
        _ => out,
    };
    if neg { format!("-{body}") } else { body }
}

fn fmt_money(v: f64, dec: usize) -> String {
    thousands(v, dec)
}

impl Stock {
    /// 收起态展示用：返回 (现价文本, 涨跌幅数字文本, 是否上涨)。
    /// 现价随主页面币种切换（人民币 ¥/克、美元 $/盎司）；无数据返回 None（模块自动隐藏）。
    pub fn collapsed_parts(&self) -> Option<(String, String, bool)> {
        let q = self.data.as_ref()?;
        let up = q.change_pct() >= 0.0;
        let price = if self.ccy == 0 {
            format!("¥{}", fmt_money(q.cny_g(), 2))
        } else {
            format!("${}", fmt_money(q.price_usd, 2))
        };
        let pct = format!("{:.2}", q.change_pct().abs());
        Some((price, pct, up))
    }
}

impl Stock {
    /// 内容区绘制。`e` 为切换淡入进度 0..1（与天气页同一语义）。
    pub fn draw(
        &mut self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        rect: egui::Rect,
        e: f32,
        bg: [u8; 3],
        _radius: f32,
    ) {
        let a = (((e - 0.5) * 2.0) * 255.0).clamp(0.0, 255.0) as u8;
        let ink = egui::Color32::from_rgba_unmultiplied(233, 236, 242, a);
        let muted = egui::Color32::from_rgba_unmultiplied(150, 158, 175, a);
        let muted2 = egui::Color32::from_rgba_unmultiplied(107, 113, 128, a);
        let mint = egui::Color32::from_rgba_unmultiplied(52, 211, 153, a);
        let coral = egui::Color32::from_rgba_unmultiplied(242, 110, 92, a);
        let amber = egui::Color32::from_rgba_unmultiplied(230, 178, 60, a);
        let card_fill = mix(bg, [255, 255, 255], 0.05, a);
        let card_stroke = mix(bg, [255, 255, 255], 0.10, a);
        let track_fill = mix(bg, [255, 255, 255], 0.06, a);
        let active_fill = mix(bg, [52, 211, 153], 0.18, a);

        let x0 = rect.left() + 16.0;
        let x1 = rect.right() - 16.0;
        let ct = rect.top();

        // --- 无数据：加载态 / 失败态 ---
        let Some(q) = self.data.clone() else {
            let failed = self.err.is_some();
            let title = if failed { "黄金行情加载失败" } else { "黄金行情加载中…" };
            painter.text(
                egui::pos2(rect.center().x, rect.center().y - 10.0),
                egui::Align2::CENTER_CENTER,
                title,
                prop(13.0),
                muted,
            );
            if let Some(err) = &self.err {
                let g = ui.fonts(|f| f.layout(err.clone(), prop(10.0), muted2, (x1 - x0).max(160.0)));
                painter.galley(egui::pos2(rect.center().x - g.size().x * 0.5, rect.center().y + 8.0), g, muted2);
            }
            let hit = egui::Rect::from_center_size(egui::pos2(rect.center().x, rect.center().y + 40.0), egui::vec2(96.0, 24.0));
            let resp = ui.interact(hit, ui.id().with("st_retry"), egui::Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
            painter.text(hit.center(), egui::Align2::CENTER_CENTER, "↻ 重试", prop(11.0), if resp.hovered() { mint } else { muted });
            if resp.clicked() {
                self.err = None;
                self.start_fetch();
            }
            ui.ctx().request_repaint_after(Duration::from_millis(60));
            return;
        };

        let up = q.change_usd() >= 0.0;
        let move_col = if up { coral } else { mint };

        // --- 标题行：黄金 + 实时/离线 徽标 ---
        let title_y = ct + 16.0;
        let tr = painter.text(egui::pos2(x0, title_y), egui::Align2::LEFT_CENTER, "黄金", bold(16.5), ink);
        let badge_txt = if self.err.is_some() { "离线" } else { "实时" };
        self.draw_badge(painter, egui::pos2(tr.right() + 8.0, title_y), badge_txt, self.err.is_some(), a, bg);

        // --- 右上角：汇率 + 币种切换 ---
        self.draw_toggle(ui, painter, x1, title_y, a, bg);
        // 汇率（USD/CNY）放到「¥人民币 / $美元」标签左侧
        painter.text(egui::pos2(x1 - 108.0 - 10.0, title_y), egui::Align2::RIGHT_CENTER, format!("汇率 {:.4}", q.fx), prop(9.5), muted2);

        // --- 大价格（数字滚动过渡；只飘数字，不闪色） ---
        let price_y = ct + 50.0;
        let target_amt = if self.ccy == 0 { q.cny_g() } else { q.price_usd };
        let target_chg = if self.ccy == 0 { q.cny_change_g().abs() } else { q.change_usd().abs() };
        // 首帧 / 币种切换：直接对齐，不做滚动
        if !self.disp_init || self.disp_ccy != self.ccy {
            self.disp_amt = target_amt;
            self.disp_chg = target_chg;
            self.disp_ccy = self.ccy;
            self.disp_init = true;
        }
        // 数字缓动滚动（指数逼近，约 150~200ms 收敛）
        let k = 0.30_f64;
        self.disp_amt += (target_amt - self.disp_amt) * k;
        self.disp_chg += (target_chg - self.disp_chg) * k;
        if (target_amt - self.disp_amt).abs() > 0.005 || (target_chg - self.disp_chg).abs() > 0.005 {
            ui.ctx().request_repaint_after(Duration::from_millis(16));
        } else {
            self.disp_amt = target_amt;
            self.disp_chg = target_chg;
        }
        let amt_col = move_col;
        let (big, unit) = if self.ccy == 0 {
            (format!("¥{}", fmt_money(self.disp_amt, 2)), "/克")
        } else {
            (format!("${}", fmt_money(self.disp_amt, 2)), "/盎司")
        };
        let pr = painter.text(egui::pos2(x0, price_y), egui::Align2::LEFT_CENTER, &big, bold(31.0), amt_col);
        let ur = painter.text(egui::pos2(pr.right() + 5.0, price_y + 6.0), egui::Align2::LEFT_CENTER, unit, prop(11.5), muted);
        let price_left_bound = ur.right();

        // 涨跌（右上，与价格同基准；涨跌额同步滚动）
        // 今日涨跌与「较昨15:00」参考值统一字体（bold 12），不再一粗一细
        let sgn = if up { "+" } else { "-" };
        let chg_text = format!("{}{} ({}{:.2}%)", sgn, fmt_money(self.disp_chg, 2), sgn, q.change_pct().abs());
        let chg_r = painter.text(egui::pos2(x1, price_y), egui::Align2::RIGHT_CENTER, chg_text, bold(12.0), move_col);
        // 较昨15:00 参考涨跌：放在今日涨幅左侧的空白处（红涨绿跌），不占用下方统计行。
        // 汇率已移到右上角，这里空间充足，完整显示「金额 (百分比)」；极端窄窗仍兜底为仅金额避免重叠。
        {
            let us = if self.ccy == 0 { "¥" } else { "$" };
            let lw = ui.fonts(|f| f.layout("较昨15:00".to_string(), prop(9.5), muted2, 9999.0).size().x);
            let right_limit = chg_r.left() - 14.0;
            let avail = (right_limit - (price_left_bound + 12.0)).max(0.0);
            match self.ref_1500(&q) {
                Some((d, rp)) => {
                    let ru = d >= 0.0;
                    let rc = if ru { coral } else { mint };
                    let dv = if self.ccy == 0 { d / TROY_OZ_G * q.fx } else { d };
                    let rs = if ru { "+" } else { "-" };
                    let mut rt = format!("{}{}{} ({}{:.2}%)", rs, us, fmt_money(dv.abs(), 2), rs, rp.abs());
                    let mut rw = ui.fonts(|f| f.layout(rt.clone(), bold(12.0), muted2, 9999.0).size().x);
                    if lw + 5.0 + rw > avail {
                        rt = format!("{}{}{}", rs, us, fmt_money(dv.abs(), 2));
                        rw = ui.fonts(|f| f.layout(rt.clone(), bold(12.0), muted2, 9999.0).size().x);
                    }
                    let total = lw + 5.0 + rw;
                    let start_x = (right_limit - total).max(price_left_bound + 12.0);
                    let lab = painter.text(egui::pos2(start_x, price_y), egui::Align2::LEFT_CENTER, "较昨15:00", prop(9.5), muted2);
                    painter.text(egui::pos2(lab.right() + 5.0, price_y), egui::Align2::LEFT_CENTER, &rt, bold(12.0), rc);
                }
                None => {
                    let start_x = right_limit - (lw + 5.0 + 10.0);
                    let lab = painter.text(egui::pos2(start_x, price_y), egui::Align2::LEFT_CENTER, "较昨15:00", prop(9.5), muted2);
                    painter.text(egui::pos2(lab.right() + 5.0, price_y), egui::Align2::LEFT_CENTER, "—", bold(12.0), muted2);
                }
            }
        }

        // --- 副行（国际价 / 汇率 / 较昨收）已按用户要求移除：汇率已在右上角展示 ---

        // --- 统计一行（今开/最高/最低/昨收，单行；金额随人民币/美元切换） ---
        let stats_y = ct + 80.0;
        let stats = [("今开", q.open), ("最高", q.high), ("最低", q.low), ("昨收", q.prev_close)];
        let colw = (x1 - x0) / 4.0;
        let unit_s = if self.ccy == 0 { "¥" } else { "$" };
        for (i, (label, val)) in stats.iter().enumerate() {
            let cx = x0 + i as f32 * colw;
            let lr = painter.text(egui::pos2(cx, stats_y), egui::Align2::LEFT_CENTER, *label, prop(9.5), muted2);
            let disp = if self.ccy == 0 { *val / TROY_OZ_G * q.fx } else { *val };
            painter.text(egui::pos2(lr.right() + 5.0, stats_y), egui::Align2::LEFT_CENTER, format!("{}{}", unit_s, fmt_money(disp, 2)), bold(12.5), ink);
        }

        // --- 走势图（周期可切换：今日分时 / 2日 / 5日 / 日K） ---
        let chart_top = stats_y + 12.0;
        let chart_h = (rect.bottom() - 12.0 - chart_top).max(120.0);
        let chart = egui::Rect::from_min_size(egui::pos2(x0, chart_top), egui::vec2(x1 - x0, chart_h));
        painter.rect(chart, 9.0, mix(bg, [255, 255, 255], 0.035, a), egui::Stroke::new(1.0, card_stroke), egui::StrokeKind::Inside);
        self.draw_period_tabs(ui, painter, chart, a, bg);
        // 切换周期时重置视图窗口（否则日K的缩放/平移位置会带到月K/年K）
        if self.period != self.prev_period {
            self.prev_period = self.period;
            self.k_right = -1.0;
            self.k_view = KLINE_BARS;
        }
        let ccy = self.ccy;
        match self.period {
            3 => self.draw_daily_k(ui, painter, chart, a, bg, ccy, q.fx),
            4 => {
                let agg = aggregate_daily(&self.daily, false);
                draw_candles(&mut self.k_view, &mut self.k_right, ui, painter, chart, a, bg, ccy, q.fx, &agg, 1);
            }
            5 => {
                let agg = aggregate_daily(&self.daily, true);
                draw_candles(&mut self.k_view, &mut self.k_right, ui, painter, chart, a, bg, ccy, q.fx, &agg, 2);
            }
            1 => self.draw_multi_day(painter, chart, a, bg, ccy, q.fx, 2),
            2 => self.draw_multi_day(painter, chart, a, bg, ccy, q.fx, 5),
            _ => self.draw_intraday(painter, chart, a, bg, ccy, q.fx),
        }

        // --- 换算条（已按用户要求移除） ---

        // 底栏已按用户要求移除（不再显示来源/更新时间/刷新按钮）；仅保留轻量重绘节拍确保数据更新及时呈现。
        ui.ctx().request_repaint_after(Duration::from_secs(1));
    }

    fn draw_badge(&self, painter: &egui::Painter, at: egui::Pos2, text: &str, offline: bool, a: u8, bg: [u8; 3]) {
        // 与右上角「人民币 / 美元」选中态胶囊保持完全一致的样式：
        // 同高度 22、同圆角、同 mint 预混底色（mix 避免低 alpha 放大）+ mint/muted 文本。
        let h = 22.0;
        let rgb = if offline { [150u8, 158u8, 175u8] } else { [52u8, 211u8, 153u8] };
        let fill = mix(bg, rgb, if offline { 0.12 } else { 0.18 }, a);
        let fg = egui::Color32::from_rgba_unmultiplied(rgb[0], rgb[1], rgb[2], a);
        let tw = 42.0;
        let r = egui::Rect::from_min_size(egui::pos2(at.x, at.y - h * 0.5), egui::vec2(tw, h));
        painter.rect(r, h * 0.5, fill, egui::Stroke::NONE, egui::StrokeKind::Inside);
        painter.text(r.center(), egui::Align2::CENTER_CENTER, text, prop(10.0), fg);
    }

    fn draw_toggle(&mut self, ui: &mut egui::Ui, painter: &egui::Painter, right: f32, cy: f32, a: u8, bg: [u8; 3]) {
        let seg_w = 52.0;
        let h = 22.0;
        let total_w = seg_w * 2.0 + 4.0;
        let rect = egui::Rect::from_min_size(egui::pos2(right - total_w, cy - h * 0.5), egui::vec2(total_w, h));
        let track = mix(bg, [255, 255, 255], 0.06, a);
        painter.rect(rect, h * 0.5, track, egui::Stroke::NONE, egui::StrokeKind::Inside);
        // 选中滑块
        let sel = self.ccy as f32;
        let thumb = egui::Rect::from_min_size(
            egui::pos2(rect.left() + 2.0 + sel * seg_w, rect.top() + 2.0),
            egui::vec2(seg_w, h - 4.0),
        );
        painter.rect(thumb, (h - 4.0) * 0.5, mix(bg, [52, 211, 153], 0.18, a), egui::Stroke::NONE, egui::StrokeKind::Inside);
        let mint = egui::Color32::from_rgba_unmultiplied(52, 211, 153, a);
        let muted = egui::Color32::from_rgba_unmultiplied(150, 158, 175, a);
        for (i, label) in ["¥ 人民币", "$ 美元"].iter().enumerate() {
            let seg = egui::Rect::from_min_size(egui::pos2(rect.left() + 2.0 + i as f32 * seg_w, rect.top() + 2.0), egui::vec2(seg_w, h - 4.0));
            painter.text(seg.center(), egui::Align2::CENTER_CENTER, *label, prop(9.5), if i as u8 == self.ccy { mint } else { muted });
            let resp = ui.interact(seg, ui.id().with(("st_ccy", i)), egui::Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
            if resp.clicked() && self.ccy != i as u8 {
                self.ccy = i as u8;
                ui.ctx().request_repaint();
            }
        }
    }

    fn draw_intraday(&self, painter: &egui::Painter, chart: egui::Rect, a: u8, bg: [u8; 3], ccy: u8, fx: f64) {
        let amber = egui::Color32::from_rgba_unmultiplied(230, 178, 60, a);
        let muted2 = egui::Color32::from_rgba_unmultiplied(107, 113, 128, a);
        let pad_l = 8.0;
        let pad_r = 62.0; // 右侧留给 Y 轴刻度标签（金额）
        let top = chart.top() + 34.0;
        let bottom = chart.bottom() - 12.0;
        let left = chart.left() + pad_l;
        let right = chart.right() - pad_r;
        // 原始分时价均为 美元/盎司；换算成与主价一致的「金额」：
        //   美元口径 → 美元/盎司；人民币口径 → 人民币/克（与顶部大价格同单位）
        let conv = |v: f32| -> f64 {
            let usd_oz = v as f64;
            if ccy == 0 {
                usd_oz / TROY_OZ_G * fx
            } else {
                usd_oz
            }
        };
        let unit = if ccy == 0 { "¥" } else { "$" };
        // 分时图：把「今日开盘 → 现在」已走出的全部分钟点等距铺满整宽，横向充分展开、清晰可读；
        // 右端即当前时刻（呼吸脉冲点）。两端标注「07:00 开」「现在」。
        let data: Vec<f32> = self
            .series
            .iter()
            .cloned()
            .filter(|v| v.is_finite() && *v > 0.0)
            .collect();
        if data.len() < 2 {
            let y = (top + bottom) * 0.5;
            painter.line_segment([egui::pos2(left, y), egui::pos2(right, y)], egui::Stroke::new(1.0, mix(bg, [255, 255, 255], 0.10, a)));
            painter.text(egui::pos2(chart.center().x, y - 10.0), egui::Align2::CENTER_CENTER, "分时数据加载中…", prop(9.0), mix(bg, [150, 158, 175], 1.0, a));
            return;
        }
        let mut mx = f64::MIN;
        let mut mn = f64::MAX;
        for v in &data {
            let c = conv(*v);
            mx = mx.max(c);
            mn = mn.min(c);
        }
        let span = (mx - mn).max(1e-6);
        let m = data.len();
        let denom = (m - 1).max(1) as f32;
        let px = |j: usize| left + (right - left) * (j as f32 / denom);
        let py = |v: f32| bottom - (bottom - top) * (((conv(v) - mn) / span) as f32);
        // Y 轴：三条金额刻度线（上=高，中，下=低），随人民币/美元自动切换
        for k in 0..=2 {
            let f = k as f64 / 2.0;
            let val = mn + (mx - mn) * f;
            let y = bottom - (bottom - top) * (k as f32 / 2.0);
            painter.line_segment([egui::pos2(left, y), egui::pos2(right, y)], egui::Stroke::new(1.0, mix(bg, [255, 255, 255], 0.06, a)));
            painter.text(
                egui::pos2(chart.right() - 6.0, y),
                egui::Align2::RIGHT_CENTER,
                format!("{}{}", unit, fmt_money(val, 2)),
                prop(8.5),
                muted2,
            );
        }
        // X 轴两端：开盘时间 / 现在
        painter.text(egui::pos2(left, chart.bottom() - 4.0), egui::Align2::LEFT_BOTTOM, "07:00 开", prop(8.0), muted2);
        painter.text(egui::pos2(right, chart.bottom() - 4.0), egui::Align2::RIGHT_BOTTOM, "现在", prop(8.0), muted2);
        // 自适应降采样：当分钟点密度超过绘图区像素宽度时，用 LTTB 保留趋势与极值，
        // 避免长时间/时间紧凑时线条糊成一团（股市分时图常规做法）；密度不高时保留全部点。
        let target = ((right - left).max(1.0) as usize).clamp(24, 480);
        let idxs: Vec<usize> = if data.len() > target {
            lttb_indices(&data, &conv, target)
        } else {
            (0..data.len()).collect()
        };
        let pts: Vec<egui::Pos2> = idxs.iter().map(|&j| egui::pos2(px(j), py(data[j]))).collect();
        // 单条清晰折线（无面积填充，避免非凸多边形乱渲染）
        painter.add(egui::Shape::line(pts.clone(), egui::Stroke::new(1.3, amber)));
        // 当前点位「呼吸」效果：向外脉冲的光环 + 呼吸实心点，16ms 刷新保证顺滑
        if let Some(last) = pts.last() {
            let now = painter.ctx().input(|i| i.time) as f32;
            painter.ctx().request_repaint_after(Duration::from_millis(16));
            // 当前点呼吸圆点：半径跟随细线收小，避免压住曲线端点
            let phase = (now * 1.15).fract(); // 0..1，约 0.87s 一次
            let fadein = a as f32 / 255.0;
            let ring_r = 2.0 + phase * 3.6; // 2.0 → 5.6
            let ring_a = ((1.0 - phase) * 150.0 * fadein) as u8;
            painter.circle_stroke(*last, ring_r, egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(245, 200, 96, ring_a)));
            let core_glow = 1.9 + (1.0 - phase) * 0.9;
            painter.circle_filled(*last, core_glow, egui::Color32::from_rgba_unmultiplied(245, 200, 96, (58.0 * fadein) as u8));
            painter.circle_filled(*last, 1.7, amber);
        }
    }

    /// 周期选择胶囊（今日 / 2日 / 5日 / 日K），样式与币种切换一致。
    fn draw_period_tabs(&mut self, ui: &mut egui::Ui, painter: &egui::Painter, chart: egui::Rect, a: u8, bg: [u8; 3]) {
        let labels = ["今日", "2日", "5日", "日K", "月K", "年K"];
        let seg_w = 34.0;
        let h = 20.0;
        let total_w = seg_w * labels.len() as f32 + 4.0;
        let track = egui::Rect::from_min_size(egui::pos2(chart.left() + 8.0, chart.top() + 6.0), egui::vec2(total_w, h));
        painter.rect(track, h * 0.5, mix(bg, [255, 255, 255], 0.06, a), egui::Stroke::NONE, egui::StrokeKind::Inside);
        let sel = self.period as f32;
        let thumb = egui::Rect::from_min_size(
            egui::pos2(track.left() + 2.0 + sel * seg_w, track.top() + 2.0),
            egui::vec2(seg_w, h - 4.0),
        );
        painter.rect(thumb, (h - 4.0) * 0.5, mix(bg, [52, 211, 153], 0.18, a), egui::Stroke::NONE, egui::StrokeKind::Inside);
        let mint = egui::Color32::from_rgba_unmultiplied(52, 211, 153, a);
        let muted = egui::Color32::from_rgba_unmultiplied(150, 158, 175, a);
        for (i, label) in labels.iter().enumerate() {
            let seg = egui::Rect::from_min_size(
                egui::pos2(track.left() + 2.0 + i as f32 * seg_w, track.top()),
                egui::vec2(seg_w, h),
            );
            painter.text(seg.center(), egui::Align2::CENTER_CENTER, *label, prop(9.5), if i as u8 == self.period { mint } else { muted });
            let resp = ui.interact(seg, ui.id().with(("st_period", i)), egui::Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
            if resp.clicked() && self.period != i as u8 {
                self.period = i as u8;
                ui.ctx().request_repaint();
            }
        }
    }

    /// 2日 / 5日 走势：用分钟级历史K线（PAXG≈现货金）画连续曲线，末值校准到当前现货价。
    /// 拿不到分钟级数据时，回退为「历史日收盘 + 今日分时」折线（避免空白）。
    fn draw_multi_day(&self, painter: &egui::Painter, chart: egui::Rect, a: u8, bg: [u8; 3], ccy: u8, fx: f64, days: usize) {
        let amber = egui::Color32::from_rgba_unmultiplied(230, 178, 60, a);
        let muted2 = egui::Color32::from_rgba_unmultiplied(107, 113, 128, a);
        let unit = if ccy == 0 { "¥" } else { "$" };
        let conv = |usd_oz: f64| -> f64 { if ccy == 0 { usd_oz / TROY_OZ_G * fx } else { usd_oz } };
        let left = chart.left() + 8.0;
        let right = chart.right() - 62.0;
        let top = chart.top() + 34.0;
        let bottom = chart.bottom() - 14.0;
        let per_day = 96usize; // 15 分钟/根 × 96 = 24h

        // 1) 首选：分钟级连续K线（真正连续的曲线）
        if self.md.len() >= 2 {
            let want = (days * per_day).min(self.md.len()).max(2);
            let seg = &self.md[self.md.len() - want..];
            // 把 PAXG 末值对齐到当前现货价，消除代币溢价/贴水，保证与顶部现价一致、各周期衔接
            let last_paxg = seg.last().map(|x| x.1).unwrap_or(0.0);
            let factor = match (&self.data, last_paxg > 1.0) {
                (Some(q), true) => q.price_usd / last_paxg,
                _ => 1.0,
            };
            let vals: Vec<f64> = seg.iter().map(|(_, c)| conv(*c * factor)).collect();
            let mut mx = f64::MIN;
            let mut mn = f64::MAX;
            for v in &vals {
                mx = mx.max(*v);
                mn = mn.min(*v);
            }
            let span = (mx - mn).max(1e-6);
            let n = vals.len() as f32;
            let px = |i: f32| left + (right - left) * (i / (n - 1.0));
            let py = |v: f64| bottom - (bottom - top) * (((v - mn) / span) as f32);
            for k in 0..=2 {
                let f = k as f64 / 2.0;
                let val = mn + (mx - mn) * f;
                let y = bottom - (bottom - top) * (k as f32 / 2.0);
                painter.line_segment([egui::pos2(left, y), egui::pos2(right, y)], egui::Stroke::new(1.0, mix(bg, [255, 255, 255], 0.06, a)));
                painter.text(egui::pos2(chart.right() - 6.0, y), egui::Align2::RIGHT_CENTER, format!("{}{}", unit, fmt_money(val, 2)), prop(8.5), muted2);
            }
            // 每日分隔竖线（每 96 根 = 1 天）并在顶部标日期
            let mut i = per_day;
            while i < vals.len() {
                let x = px(i as f32);
                painter.line_segment([egui::pos2(x, top), egui::pos2(x, bottom)], egui::Stroke::new(1.0, mix(bg, [255, 255, 255], 0.05, a)));
                painter.text(egui::pos2(x + 2.0, top + 1.0), egui::Align2::LEFT_TOP, fmt_ms_local(seg[i].0), prop(8.0), muted2);
                i += per_day;
            }
            painter.text(egui::pos2(left, chart.bottom() - 4.0), egui::Align2::LEFT_BOTTOM, fmt_ms_local(seg[0].0), prop(8.0), muted2);
            painter.text(egui::pos2(right, chart.bottom() - 4.0), egui::Align2::RIGHT_BOTTOM, "现在", prop(8.0), muted2);
            let pts: Vec<egui::Pos2> = vals.iter().enumerate().map(|(i, v)| egui::pos2(px(i as f32), py(*v))).collect();
            painter.add(egui::Shape::line(pts.clone(), egui::Stroke::new(1.3, amber)));
            if let Some(last) = pts.last() {
                painter.circle_filled(*last, 1.7, amber);
            }
            return;
        }

        // 2) 回退：历史日收盘 + 今日分时（旧折线逻辑，分钟级数据缺失时兜底）
        if self.daily.is_empty() {
            let y = (top + bottom) * 0.5;
            painter.text(egui::pos2(chart.center().x, y), egui::Align2::CENTER_CENTER, "走势数据加载中…", prop(9.0), muted2);
            return;
        }
        let b = days.min(self.daily.len());
        let bars = &self.daily[self.daily.len() - b..];
        let mut xy: Vec<(f32, f64)> = Vec::new();
        for i in 0..bars.len() {
            if i < bars.len() - 1 {
                xy.push((i as f32 + 0.5, conv(bars[i].close)));
            } else {
                let s: Vec<f32> = self.series.iter().cloned().filter(|v| v.is_finite() && *v > 0.0).collect();
                if s.len() >= 2 {
                    let l = s.len() as f32;
                    for (k, v) in s.iter().enumerate() {
                        xy.push((i as f32 + (k as f32 + 0.5) / l, conv(*v as f64)));
                    }
                } else {
                    xy.push((i as f32 + 0.5, conv(bars[i].close)));
                }
            }
        }
        if xy.len() < 2 {
            return;
        }
        let mut mx = f64::MIN;
        let mut mn = f64::MAX;
        for (_, v) in &xy {
            mx = mx.max(*v);
            mn = mn.min(*v);
        }
        let span = (mx - mn).max(1e-6);
        let domain = b as f32;
        let px = |x: f32| left + (right - left) * (x / domain);
        let py = |v: f64| bottom - (bottom - top) * (((v - mn) / span) as f32);
        for k in 0..=2 {
            let f = k as f64 / 2.0;
            let val = mn + (mx - mn) * f;
            let y = bottom - (bottom - top) * (k as f32 / 2.0);
            painter.line_segment([egui::pos2(left, y), egui::pos2(right, y)], egui::Stroke::new(1.0, mix(bg, [255, 255, 255], 0.06, a)));
            painter.text(egui::pos2(chart.right() - 6.0, y), egui::Align2::RIGHT_CENTER, format!("{}{}", unit, fmt_money(val, 2)), prop(8.5), muted2);
        }
        let first = bars.first().map(|b| b.date.get(5..).unwrap_or(&b.date).to_string()).unwrap_or_default();
        painter.text(egui::pos2(left, chart.bottom() - 4.0), egui::Align2::LEFT_BOTTOM, first, prop(8.0), muted2);
        painter.text(egui::pos2(right, chart.bottom() - 4.0), egui::Align2::RIGHT_BOTTOM, "现在", prop(8.0), muted2);
        let pts: Vec<egui::Pos2> = xy.iter().map(|(x, v)| egui::pos2(px(*x), py(*v))).collect();
        painter.add(egui::Shape::line(pts.clone(), egui::Stroke::new(1.3, amber)));
        if let Some(last) = pts.last() {
            painter.circle_filled(*last, 1.7, amber);
        }
    }

    /// 日K 蜡烛图（真实日线 OHLC），涨红跌绿，Y 轴=金额，随人民币/美元切换。
    fn draw_daily_k(&mut self, ui: &mut egui::Ui, painter: &egui::Painter, chart: egui::Rect, a: u8, bg: [u8; 3], ccy: u8, fx: f64) {
        draw_candles(&mut self.k_view, &mut self.k_right, ui, painter, chart, a, bg, ccy, fx, &self.daily, 0);
    }
}

/// 通用蜡烛图绘制（日K / 月K / 年K 共用）：拖动平移 + 滚轮缩放。
/// `label_mode`: 0=MM-DD(日) / 1=YYYY-MM(月) / 2=YYYY(年)。
fn draw_candles(
    k_view: &mut usize,
    k_right: &mut f32,
    ui: &mut egui::Ui,
    painter: &egui::Painter,
    chart: egui::Rect,
    a: u8,
    bg: [u8; 3],
    ccy: u8,
    fx: f64,
    bars_all: &[DailyBar],
    label_mode: u8,
) {
    let muted2 = egui::Color32::from_rgba_unmultiplied(107, 113, 128, a);
    let coral = egui::Color32::from_rgba_unmultiplied(242, 110, 92, a);
    let mint = egui::Color32::from_rgba_unmultiplied(52, 211, 153, a);
    let unit = if ccy == 0 { "¥" } else { "$" };
    let conv = |v: f32| -> f64 {
        let usd_oz = v as f64;
        if ccy == 0 { usd_oz / TROY_OZ_G * fx } else { usd_oz }
    };
    let left = chart.left() + 8.0;
    let right = chart.right() - 62.0;
    let top = chart.top() + 34.0;
    let bottom = chart.bottom() - 14.0;
    let len = bars_all.len();
    if len < 2 {
        let y = (top + bottom) * 0.5;
        painter.text(egui::pos2(chart.center().x, y), egui::Align2::CENTER_CENTER, "K线数据加载中…", prop(9.0), muted2);
        return;
    }

    // ---- 交互：拖动平移 + 滚轮缩放 ----
    if *k_right < 0.0 || *k_right > len as f32 {
        *k_right = len as f32;
    }
    let plot = egui::Rect::from_min_max(egui::pos2(left, top), egui::pos2(right, bottom));
    let drag = ui.interact(plot, ui.id().with("st_k_drag"), egui::Sense::drag());
    let plot_w = (right - left).max(1.0);
    let view0 = (*k_view).clamp(10, len) as f32;
    if drag.dragged() {
        let dx = drag.drag_delta().x;
        if dx.abs() > 0.0 {
            // 拖动平移：向右拖看更早，向左拖看更新；右端索引在 [view, len] 内
            let bars_per_px = view0 / plot_w;
            *k_right = (*k_right - dx * bars_per_px).clamp(view0, len as f32);
            ui.ctx().request_repaint_after(Duration::from_millis(5));
        }
    }
    if drag.hovered() {
        let scroll = ui.input(|i| i.raw_scroll_delta.y);
        if scroll.abs() > 0.1 {
            // 滚轮缩放：上滚放大（根数变少），下滚缩小（根数变多）
            let factor = (1.0 - scroll * 0.0015).clamp(0.75, 1.33);
            let maxv = (len as i64).min(2500).max(10);
            let nv = (*k_view as f32 * factor).round() as i64;
            *k_view = nv.clamp(10, maxv) as usize;
            let vf = *k_view as f32;
            *k_right = (*k_right).clamp(vf, len as f32);
            ui.ctx().request_repaint_after(Duration::from_millis(5));
        }
    }

    let view = (*k_view).clamp(2, len).max(2);
    let end = ((*k_right).round() as usize).clamp(view, len);
    let start = end - view;
    let bars = &bars_all[start..end];
    let mut mx = f64::MIN;
    let mut mn = f64::MAX;
    for bar in bars {
        mx = mx.max(conv(bar.high as f32));
        mn = mn.min(conv(bar.low as f32));
    }
    let span = (mx - mn).max(1e-6);
    let n = bars.len() as f32;
    let px = |x: f32| left + (right - left) * (x / n);
    let py = |v: f64| bottom - (bottom - top) * (((v - mn) / span) as f32);
    for k in 0..=2 {
        let f = k as f64 / 2.0;
        let val = mn + (mx - mn) * f;
        let y = bottom - (bottom - top) * (k as f32 / 2.0);
        painter.line_segment([egui::pos2(left, y), egui::pos2(right, y)], egui::Stroke::new(1.0, mix(bg, [255, 255, 255], 0.06, a)));
        painter.text(egui::pos2(chart.right() - 6.0, y), egui::Align2::RIGHT_CENTER, format!("{}{}", unit, fmt_money(val, 2)), prop(8.5), muted2);
    }
    let bw = ((right - left) / n * 0.62).clamp(1.0, 14.0);
    for (i, bar) in bars.iter().enumerate() {
        let x = px(i as f32 + 0.5);
        let up = bar.close >= bar.open;
        let col = if up { coral } else { mint };
        let yh = py(conv(bar.high as f32));
        let yl = py(conv(bar.low as f32));
        painter.line_segment([egui::pos2(x, yh), egui::pos2(x, yl)], egui::Stroke::new(1.0, col));
        let yo = py(conv(bar.open as f32));
        let yc = py(conv(bar.close as f32));
        let y0 = yo.min(yc);
        let y1 = yo.max(yc);
        let body = egui::Rect::from_min_max(egui::pos2(x - bw * 0.5, y0), egui::pos2(x + bw * 0.5, y1.max(y0 + 1.0)));
        painter.rect_filled(body, 1.0, col);
    }
    let first = bars.first().map(|b| bar_label(&b.date, label_mode)).unwrap_or_default();
    let last = bars.last().map(|b| bar_label(&b.date, label_mode)).unwrap_or_default();
    painter.text(egui::pos2(left, chart.bottom() - 4.0), egui::Align2::LEFT_BOTTOM, first, prop(8.0), muted2);
    painter.text(egui::pos2(right, chart.bottom() - 4.0), egui::Align2::RIGHT_BOTTOM, last, prop(8.0), muted2);
    // 可平移/缩放提示（仅当存在更多历史或已缩放时）
    if len > view {
        painter.text(egui::pos2((left + right) * 0.5, chart.bottom() - 4.0), egui::Align2::CENTER_BOTTOM, "拖动平移 · 滚轮缩放", prop(7.5), muted2);
    }
}

/// 把日线聚合为月K / 年K 的 OHLC：open=区间首开，high/low=区间极值，close=区间末收。
fn aggregate_daily(daily: &[DailyBar], yearly: bool) -> Vec<DailyBar> {
    let klen = if yearly { 4usize } else { 7usize };
    let key = |d: &str| -> String { d.get(0..klen).unwrap_or(d).to_string() };
    let mut out: Vec<DailyBar> = Vec::new();
    for b in daily.iter() {
        let kb = key(&b.date);
        if let Some(last) = out.last_mut() {
            if key(&last.date) == kb {
                last.high = last.high.max(b.high);
                last.low = last.low.min(b.low);
                last.close = b.close;
                continue;
            }
        }
        out.push(DailyBar { date: b.date.clone(), open: b.open, high: b.high, low: b.low, close: b.close });
    }
    out
}

/// 依模式格式化日期标签：0=MM-DD(日) / 1=YYYY-MM(月) / 2=YYYY(年)。
fn bar_label(date: &str, mode: u8) -> String {
    match mode {
        1 => date.get(0..7).unwrap_or(date).to_string(),
        2 => date.get(0..4).unwrap_or(date).to_string(),
        _ => date.get(5..).unwrap_or(date).to_string(),
    }
}

/// 毫秒时间戳 → 本地(UTC+8)「MM-DD HH:mm」。
fn fmt_ms_local(ms: i64) -> String {
    let secs = ms / 1000 + 8 * 3600;
    let days = secs.div_euclid(86400);
    let sod = secs.rem_euclid(86400);
    let (_y, m, d) = civil_from_days(days);
    format!("{:02}-{:02} {:02}:{:02}", m, d, sod / 3600, (sod % 3600) / 60)
}

/// 天数(自 1970-01-01) → (年, 月, 日)，Howard Hinnant civil_from_days 算法。
fn civil_from_days(z0: i64) -> (i64, i64, i64) {
    let z = z0 + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

/// 在 15 分钟 K 线里取最接近 ts 的收盘价（偏离超过 2 小时则视为无数据）。
fn md_price_at(md: &[(i64, f64)], ts: i64) -> Option<f64> {
    if md.is_empty() {
        return None;
    }
    let mut best: Option<f64> = None;
    let mut bd = i64::MAX;
    for &(t, p) in md {
        let d = (t - ts).abs();
        if d < bd {
            bd = d;
            best = Some(p);
        }
    }
    if bd <= 2 * 3600 * 1000 {
        best
    } else {
        None
    }
}

/// Largest-Triangle-Three-Buckets 降采样：从 data 中挑 threshold 个最能代表整体形状的点
/// （必定保留首尾点与各段峰谷），用于分时点密度过高时自适应缩小采样、保持曲线清晰可读。
fn lttb_indices(data: &[f32], conv: &impl Fn(f32) -> f64, threshold: usize) -> Vec<usize> {
    let n = data.len();
    if threshold >= n || threshold < 3 {
        return (0..n).collect();
    }
    let mut out = Vec::with_capacity(threshold);
    out.push(0usize);
    let bucket = (n - 2) as f64 / (threshold - 2) as f64;
    let mut a = 0usize;
    for i in 0..(threshold - 2) {
        let next_start = ((i + 1) as f64 * bucket) as usize + 1;
        let next_end = (((i + 2) as f64 * bucket) as usize + 1).min(n);
        let cnt = (next_end.saturating_sub(next_start)).max(1);
        let mut avg_x = 0.0f64;
        let mut avg_y = 0.0f64;
        for j in next_start..next_end {
            avg_x += j as f64;
            avg_y += conv(data[j]);
        }
        avg_x /= cnt as f64;
        avg_y /= cnt as f64;
        let range_start = (i as f64 * bucket) as usize + 1;
        let range_end = (((i + 1) as f64 * bucket) as usize + 1).min(n - 1);
        let ax = a as f64;
        let ay = conv(data[a]);
        let mut max_area = -1.0f64;
        let mut chosen = range_start;
        for j in range_start..range_end.max(range_start + 1) {
            if j >= n {
                break;
            }
            let area = ((ax - avg_x) * (conv(data[j]) - ay) - (ax - j as f64) * (avg_y - ay)).abs();
            if area > max_area {
                max_area = area;
                chosen = j;
            }
        }
        out.push(chosen);
        a = chosen;
    }
    out.push(n - 1);
    out
}
