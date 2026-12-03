use crate::model::*;
use anyhow::{Context, Result, ensure};
use chrono::{Datelike, FixedOffset, Months, TimeZone};
use serde_json::{Value, json};

pub const MAX_PRICE: u64 = 100_000_000_000;

pub fn add_months(anchor: u64, months: u32) -> Result<u64> {
    let zone = FixedOffset::east_opt(8 * 3600).unwrap();
    let date = zone
        .timestamp_opt(i64::try_from(anchor)?, 0)
        .single()
        .context("开通时间无效")?;
    let end = date
        .checked_add_months(Months::new(months))
        .context("租期超出有效日期范围")?;
    Ok(u64::try_from(end.timestamp())?)
}

pub fn cycle(anchor: u64, at: u64) -> (u64, u64) {
    let zone = FixedOffset::east_opt(8 * 3600).unwrap();
    let start = zone
        .timestamp_opt(anchor.min(i64::MAX as u64) as i64, 0)
        .single();
    let current = zone
        .timestamp_opt(at.min(i64::MAX as u64) as i64, 0)
        .single();
    let (Some(start), Some(current)) = (start, current) else {
        return (anchor, u64::MAX);
    };
    let mut count = ((current.year() - start.year()) * 12 + current.month() as i32
        - start.month() as i32)
        .max(0) as u32;
    if add_months(anchor, count).unwrap_or(u64::MAX) > at && count > 0 {
        count -= 1;
    }
    (
        add_months(anchor, count).unwrap_or(anchor),
        add_months(anchor, count + 1).unwrap_or(u64::MAX),
    )
}

pub fn effective_cycle(lease: Option<&LeasePolicy>, limits: &Limits, at: u64) -> (u64, u64) {
    if lease.is_some_and(|l| l.cycle_anchor == 0) { return (0, 0); }
    if limits.quota_cycle == QuotaCycle::OneTime {
        let start = lease.map_or(1, |l| l.cycle_anchor).max(limits.quota_reset_at);
        let end = lease.map(|l| l.expires_at).filter(|&t| t > 0).unwrap_or(u64::MAX);
        return (start, end);
    }
    let (start, end) = if let Some(l) = lease {
        cycle(l.cycle_anchor, at)
    } else {
        let zone = FixedOffset::east_opt(8 * 3600).unwrap();
        let Some(date) = zone.timestamp_opt(at.min(i64::MAX as u64) as i64, 0).single() else { return (at, u64::MAX) };
        let first = zone.with_ymd_and_hms(date.year(), date.month(), 1, 0, 0, 0).unwrap();
        (first.timestamp().max(0) as u64, first.checked_add_months(Months::new(1)).map_or(u64::MAX, |d| d.timestamp() as u64))
    };
    (if (start..end).contains(&limits.quota_reset_at) { limits.quota_reset_at } else { start }, end)
}

pub fn term_months(term: &str) -> Result<u32> {
    Ok(match term {
        "monthly" => 1,
        "quarterly" => 3,
        "yearly" => 12,
        _ => anyhow::bail!("请选择月付、季付或年付"),
    })
}

pub fn price(prices: &Prices, term: &str) -> Result<u64> {
    term_months(term)?;
    match term {
        "monthly" => prices.monthly,
        "quarterly" => prices.quarterly,
        _ => prices.yearly,
    }
    .context("该代理未开放所选报价档位")
}

pub fn renew(rental: &mut Rental, term: &str, at: u64) -> Result<u64> {
    renew_with_options(rental, term, None, false, at)
}

pub fn renew_with_options(
    rental: &mut Rental,
    term: &str,
    custom_days: Option<u32>,
    first_use: bool,
    at: u64,
) -> Result<u64> {
    ensure!(
        !rental.awaiting_first_use(),
        "该线路已有待首连激活的租期权益，请待客户首次连接激活后再续费"
    );
    let previous = rental.expires_at;
    if term == "days" {
        let days = custom_days.context("请填写自定义开通天数")?;
        ensure!((1..=3650).contains(&days), "自定义天数须为 1–3650 天");
        if first_use {
            ensure!(
                rental.started_at == 0 || (rental.expires_at > 0 && rental.expires_at <= at),
                "使用中的代理不能改为待首次连接激活；请直接续期或等过期后重新制卡"
            );
            rental.started_at = 0;
            rental.expires_at = 0;
            rental.paid_months = 0;
            rental.pending_days = days;
            rental.pending_months = 0;
            rental.activation_nonce = at.max(1).max(rental.activation_nonce.saturating_add(1));
            return Ok(previous);
        }
        let active = rental.started_at > 0 && rental.expires_at > at;
        let anchor = if active { rental.started_at } else { at };
        let base = if active { rental.expires_at } else { at };
        let expires_at = base.checked_add(u64::from(days).saturating_mul(86400)).context("租期超出有效日期范围")?;
        rental.started_at = anchor;
        rental.expires_at = expires_at;
        rental.paid_months = 0;
        rental.pending_days = 0;
        rental.pending_months = 0;
        return Ok(previous);
    }
    let months = term_months(term)?;
    price(&rental.prices, term)?;
    if first_use {
        ensure!(
            rental.started_at == 0 || (rental.expires_at > 0 && rental.expires_at <= at),
            "使用中的代理不能改为待首次连接激活；请直接续期或等过期后重新制卡"
        );
        ensure!(months <= 1200, "最长租期为 100 年");
        rental.started_at = 0;
        rental.expires_at = 0;
        rental.paid_months = 0;
        rental.pending_days = 0;
        rental.pending_months = months;
        rental.activation_nonce = at.max(1).max(rental.activation_nonce.saturating_add(1));
        return Ok(previous);
    }
    let (anchor, paid_months, expires_at) = if rental.started_at > 0 && rental.expires_at > at {
        if rental.paid_months > 0
            && add_months(rental.started_at, rental.paid_months).ok() == Some(rental.expires_at)
        {
            let total = rental.paid_months.checked_add(months).context("租期过长")?;
            ensure!(total <= 1200, "最长租期为 100 年");
            (rental.started_at, total, add_months(rental.started_at, total)?)
        } else {
            ensure!(months <= 1200, "最长租期为 100 年");
            (rental.started_at, 0, add_months(rental.expires_at, months)?)
        }
    } else {
        ensure!(months <= 1200, "最长租期为 100 年");
        (at, months, add_months(at, months)?)
    };
    rental.started_at = anchor;
    rental.paid_months = paid_months;
    rental.expires_at = expires_at;
    rental.pending_days = 0;
    rental.pending_months = 0;
    Ok(previous)
}

pub fn resolved_policy(rental: Option<&Rental>, traffic: Option<&Traffic>) -> Option<LeasePolicy> {
    rental.map(|r| {
        let (nonce, activated_at) = traffic.map_or((0, 0), |t| (t.activated_nonce, t.activated_at));
        r.policy().resolved(nonce, activated_at)
    })
}

pub fn materialize_first_use(rental: &mut Rental, traffic: &Traffic, at: u64) -> Result<bool> {
    if !rental.awaiting_first_use()
        || traffic.activated_nonce != rental.activation_nonce
        || traffic.activated_at == 0
    {
        return Ok(false);
    }
    let activated_at = traffic.activated_at.min(at.max(1)).max(1);
    let resolved = rental.policy().try_resolved(traffic.activated_nonce, activated_at)?;
    if resolved.awaiting_first_use() {
        return Ok(false);
    }
    rental.started_at = resolved.cycle_anchor;
    rental.expires_at = resolved.expires_at;
    if rental.pending_months > 0 {
        rental.paid_months = rental.pending_months;
    }
    rental.pending_days = 0;
    rental.pending_months = 0;
    Ok(true)
}

pub fn traffic<'a>(doc: &'a Document, line: &Line) -> Option<&'a Traffic> {
    doc.applied_lines
        .iter()
        .find(|l| l.id == line.id)
        .unwrap_or(line)
        .hops
        .first()
        .and_then(|h| doc.nodes.iter().find(|n| n.id == h.node_id))
        .and_then(|n| n.report.traffic.get(&line.id))
}

pub fn safe_traffic(
    rental: Option<&Rental>,
    limits: &Limits,
    traffic: Option<&Traffic>,
    at: u64,
) -> Option<Traffic> {
    let mut value = traffic?.clone();
    let policy = resolved_policy(rental, Some(&value));
    let (start, end) = effective_cycle(policy.as_ref(), limits, at);
    if value.cycle_start != start {
        value.upload = 0;
        value.download = 0;
        value.charged = Some(0);
        value.blocked = false;
        value.cycle_start = start;
    }
    value.cycle_end = end;
    Some(value)
}

pub fn sync_status(doc: &Document, line: &Line, at: u64) -> &'static str {
    let Some(applied) = doc.applied_lines.iter().find(|l| l.id == line.id) else {
        return "unpublished";
    };
    let Some(node) = applied
        .hops
        .first()
        .and_then(|h| doc.nodes.iter().find(|n| n.id == h.node_id))
    else {
        return "unpublished";
    };
    if !node.report.error.is_empty() {
        return "error";
    }
    if applied != line {
        return "unpublished";
    }
    if at.saturating_sub(node.seen) >= 15
        || !node.report.applied
        || !node.report.running
        || node.desired.as_ref().map(|d| d.revision.as_str()) != Some(node.report.revision.as_str())
    {
        return "pending";
    }
    "synced"
}

pub fn quota_ratio(doc: &Document, line: &Line, at: u64) -> Option<f64> {
    let mut best: Option<f64> = None;
    let mut observe = |ratio: f64| {
        if ratio.is_finite() {
            best = Some(best.map_or(ratio, |prev| prev.max(ratio)));
        }
    };
    let traffic = safe_traffic(crate::plans::lease(doc, &line.id), &line.limits, traffic(doc, line), at);
    if let (Some(t), Some(limit)) = (&traffic, line.limits.monthly_gib)
        && limit > 0.0
    {
        observe(t.used() as f64 / (limit * 1073741824.0));
    }
    for key in crate::plans::budgets(doc, &line.id) {
        if let Ok((budget, cycle, _)) = crate::plans::budget(doc, &key, at)
            && let Some(limit) = budget.monthly_gib
            && limit > 0.0
        {
            let used = doc
                .customer_ledgers
                .get(&key)
                .filter(|l| l.cycle == cycle)
                .map(|l| {
                    l.allocations
                        .values()
                        .fold(0u64, |sum, a| sum.saturating_add(a.used))
                })
                .unwrap_or(0);
            observe(used as f64 / (limit * 1073741824.0));
        }
    }
    best
}

pub fn status(doc: &Document, line: &Line, at: u64) -> &'static str {
    if !line.enabled {
        return "disabled";
    }
    let raw_traffic = traffic(doc, line);
    let lease = crate::plans::lease(doc, &line.id);
    if let Some(policy) = resolved_policy(lease, raw_traffic) {
        if policy.awaiting_first_use() {
            if !doc.applied_lines.iter().any(|l| l.id == line.id) {
                return "draft";
            }
            return "awaiting_first_use";
        }
        if policy.cycle_anchor == 0 {
            return "not_started";
        }
        if policy.expires_at > 0 && policy.expires_at <= at {
            return "expired";
        }
    }
    if !doc.applied_lines.iter().any(|l| l.id == line.id) {
        return "draft";
    }
    if crate::plans::exhausted(doc, &line.id, at) { return "quota_exhausted"; }
    let traffic = safe_traffic(lease, &line.limits, raw_traffic, at);
    if let (Some(t), Some(limit)) = (&traffic, line.limits.monthly_gib) {
        if t.used() >= (limit * 1073741824.0) as u64 {
            return "quota_exhausted";
        }
    }
    if line.hops.iter().any(|h| {
        doc.nodes
            .iter()
            .find(|n| n.id == h.node_id)
            .is_none_or(|n| at.saturating_sub(n.seen) >= 15 || !n.report.running)
    }) {
        return "offline";
    }
    "active"
}

pub fn rental_summary(rental: &Rental, limits: &Limits, at: u64, query_link_exists: bool) -> Value {
    rental_summary_with_traffic(rental, None, limits, at, query_link_exists)
}

pub fn rental_summary_with_traffic(
    rental: &Rental,
    raw_traffic: Option<&Traffic>,
    limits: &Limits,
    at: u64,
    query_link_exists: bool,
) -> Value {
    let policy = resolved_policy(Some(rental), raw_traffic).unwrap();
    let awaiting = policy.awaiting_first_use();
    let mut out = json!({
        "customer_id": rental.customer_id,
        "prices": rental.prices,
        "started_at": policy.cycle_anchor,
        "expires_at": policy.expires_at,
        "paid_months": if policy.cycle_anchor > 0 && rental.paid_months == 0 && rental.pending_months > 0 {
            rental.pending_months
        } else {
            rental.paid_months
        },
        "permanent": policy.cycle_anchor > 0 && policy.expires_at == 0,
        "next_reset_at": if !awaiting && limits.quota_cycle == QuotaCycle::Monthly {
            effective_cycle(Some(&policy), limits, at).1
        } else {
            0
        },
        "query_link_exists": query_link_exists,
    });
    if awaiting {
        out["awaiting_first_use"] = json!(true);
        if policy.pending_days > 0 {
            out["pending_days"] = json!(policy.pending_days);
        }
        if policy.pending_months > 0 {
            out["pending_months"] = json!(policy.pending_months);
        }
    }
    out
}

pub fn view(doc: &Document, line: &Line, at: u64) -> Value {
    let plan = crate::plans::for_line(doc, &line.id);
    let rental = crate::plans::lease(doc, &line.id);
    let raw_traffic = traffic(doc, line);
    let query_link_exists = if let Some(plan) = plan {
        doc.customer_query_tokens.contains_key(&plan.key())
            || plan.members.iter().any(|m| {
                m.line_ids.contains(&line.id)
                    && doc
                        .customer_query_tokens
                        .contains_key(&crate::plans::member_key(plan, m))
            })
    } else {
        rental.is_some_and(|r| !r.query_token_hash.is_empty())
    };
    let value = rental.map(|r| rental_summary_with_traffic(r, raw_traffic, &line.limits, at, query_link_exists));
    let multiplier=doc.applied_lines.iter().find(|l|l.id==line.id)
        .and_then(|l|l.hops.first()).and_then(|h|doc.nodes.iter().find(|n|n.id==h.node_id))
        .and_then(|n|n.desired.as_ref()).and_then(|d|d.config["_chain"].as_array())
        .and_then(|specs|specs.iter().find(|s|s["id"]==line.id)).and_then(|s|s["multiplier"].as_u64())
        .unwrap_or_else(||crate::resources::multiplier(doc,line).unwrap_or(1) as u64);
    json!({"multiplier":multiplier,"rental":value,"customer_plan_id":plan.map(|p|&p.id),"rental_status":status(doc,line,at),"sync_status":sync_status(doc,line,at),
        "traffic":safe_traffic(rental,&line.limits,raw_traffic,at)})
}

#[cfg(test)]
mod tests {
    use super::*;
    fn date(s: &str) -> u64 {
        chrono::DateTime::parse_from_rfc3339(s).unwrap().timestamp() as u64
    }
    fn lease(start: u64) -> Rental {
        Rental {
            prices: Prices {
                monthly: Some(2000),
                quarterly: Some(5000),
                yearly: Some(18000),
            },
            started_at: start,
            expires_at: add_months(start, 1).unwrap(),
            paid_months: 1,
            ..Default::default()
        }
    }
    #[test]
    fn edited_configuration_is_not_reported_as_synced() {
        let mut doc = Document::default();
        let mut line: Line = serde_json::from_value(json!({
            "id":"line", "name":"proxy", "kind":"vless", "enabled":true,
            "hops":[{"node_id":"node","port":443,"uuid":"uuid"}]
        })).unwrap();
        let node: Node = serde_json::from_value(json!({
            "id":"node","name":"node","host":"192.0.2.1","token_hash":"",
            "reality":{"target":"","server_name":"","private_key":"","public_key":"","short_id":""},
            "seen":now(), "report":{"running":true,"applied":true,"revision":"r"},
            "desired":{"revision":"r","config":{}}
        })).unwrap();
        doc.nodes.push(node);
        doc.applied_lines.push(line.clone());
        let at = now();
        assert_eq!(sync_status(&doc, &line, at), "synced");
        line.enabled = false;
        assert_eq!(sync_status(&doc, &line, at), "unpublished");
        doc.nodes[0].report.error = "apply failed".into();
        assert_eq!(sync_status(&doc, &line, at), "error");
        doc.nodes[0].report.error.clear();
        doc.applied_lines[0] = line.clone();
        assert_eq!(sync_status(&doc, &line, at), "synced");
        line.hops[0].port = 8443;
        assert_eq!(sync_status(&doc, &line, at), "unpublished");
    }
    #[test]
    fn calendar_months_keep_anchor_day_and_local_time() {
        let jan = date("2028-01-31T23:30:00+08:00");
        assert_eq!(
            add_months(jan, 1).unwrap(),
            date("2028-02-29T23:30:00+08:00")
        );
        assert_eq!(
            cycle(jan, date("2028-03-10T12:00:00+08:00")),
            (
                date("2028-02-29T23:30:00+08:00"),
                date("2028-03-31T23:30:00+08:00")
            )
        );
        assert_eq!(
            cycle(jan, date("2028-03-31T23:30:00+08:00")).0,
            date("2028-03-31T23:30:00+08:00")
        );
    }
    #[test]
    fn renewal_preserves_cycle_until_expiry_then_restarts() {
        let jan = date("2026-01-31T10:00:00+08:00");
        let mut r = lease(jan);
        renew(&mut r, "monthly", date("2026-02-10T00:00:00+08:00")).unwrap();
        assert_eq!(r.started_at, jan);
        assert_eq!(r.expires_at, date("2026-03-31T10:00:00+08:00"));
        let reopen = date("2026-04-05T12:00:00+08:00");
        renew(&mut r, "quarterly", reopen).unwrap();
        assert_eq!(r.started_at, reopen);
        assert_eq!(r.expires_at, date("2026-07-05T12:00:00+08:00"));
        assert_eq!(
            cycle(r.started_at, reopen).1,
            date("2026-05-05T12:00:00+08:00")
        );
    }
    #[test]
    fn effective_cycle_handles_manual_resets_calendar_boundaries_and_one_time_leases() {
        let jan = date("2028-01-01T00:00:00+08:00");
        let feb = date("2028-02-01T00:00:00+08:00");
        let march = date("2028-03-01T00:00:00+08:00");
        let reset = date("2028-01-29T13:30:00+08:00");
        let lease = lease(date("2028-01-15T08:00:00+08:00")).policy();
        let mut limits = Limits::default();
        assert_eq!(effective_cycle(None, &limits, feb - 1), (jan, feb));
        limits.quota_reset_at = reset;
        assert_eq!(effective_cycle(None, &limits, feb - 1), (reset, feb));
        assert_eq!(effective_cycle(None, &limits, feb), (feb, march));
        assert_eq!(effective_cycle(Some(&lease), &limits, feb), (reset, lease.expires_at));
        let next = cycle(lease.cycle_anchor, lease.expires_at);
        assert_eq!(effective_cycle(Some(&lease), &limits, lease.expires_at), next);
        let unopened = LeasePolicy::default();
        assert_eq!(effective_cycle(Some(&unopened), &limits, feb), (0, 0));
        limits.quota_cycle = QuotaCycle::OneTime;
        for at in [reset, feb, march] {
            assert_eq!(effective_cycle(None, &limits, at), (reset, u64::MAX));
            assert_eq!(effective_cycle(Some(&lease), &limits, at), (reset, lease.expires_at));
            assert_eq!(effective_cycle(Some(&unopened), &limits, at), (0, 0));
            let traffic = Traffic {cycle_start:reset, upload:123, ..Default::default()};
            assert_eq!(safe_traffic(None, &limits, Some(&traffic), at).unwrap().used(), 123);
        }
        limits.quota_reset_at = 0;
        assert_eq!(effective_cycle(None, &limits, march), (1, u64::MAX));
        assert_eq!(effective_cycle(Some(&lease), &limits, march), (lease.cycle_anchor, lease.expires_at));
    }

    #[test]
    fn reopening_does_not_display_previous_period_usage() {
        let r = lease(date("2026-10-15T00:00:00+08:00"));
        let t = Traffic {
            upload: 500,
            blocked: true,
            total_upload: 500,
            cycle_start: 1,
            ..Default::default()
        };
        let view = safe_traffic(Some(&r), &Limits::default(), Some(&t), r.started_at).unwrap();
        assert_eq!(
            (view.upload, view.total_upload, view.blocked),
            (0, 500, false)
        );
    }
}
