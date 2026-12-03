//! Customer entitlements use a separate ledger from infrastructure resource pools.
use crate::{model::*, resources};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Member {
    pub id: String,
    pub name: String,
    pub line_ids: Vec<String>,
    pub monthly_gib: Option<f64>,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Plan {
    pub id: String,
    pub name: String,
    pub customer_id: String,
    pub monthly_gib: f64,
    pub members: Vec<Member>,
}
impl Plan {
    pub fn key(&self) -> String { format!("plan:{}", self.id) }
    pub fn lines(&self) -> impl Iterator<Item = &String> { self.members.iter().flat_map(|m| &m.line_ids) }
}
pub fn member_key(plan: &Plan, member: &Member) -> String { format!("member:{}:{}", plan.id, member.id) }
pub fn is_budget(key: &str) -> bool { key.starts_with("plan:") || key.starts_with("member:") }
pub fn for_line<'a>(doc: &'a Document, line: &str) -> Option<&'a Plan> {
    doc.customer_plans.iter().find(|p| p.lines().any(|id| id == line))
}
pub fn lease<'a>(doc: &'a Document, line: &str) -> Option<&'a Rental> {
    if let Some(plan) = for_line(doc, line) { doc.rentals.get(&plan.key()) } else { doc.rentals.get(line) }
}
pub fn budgets(doc: &Document, line: &str) -> Vec<String> {
    let Some(plan) = for_line(doc, line) else { return vec![]; };
    let mut ids = vec![plan.key()];
    for member in &plan.members {
        if member.line_ids.iter().any(|id| id == line) { ids.push(member_key(plan, member)); }
    }
    ids
}
pub fn budget(doc: &Document, key: &str, at: u64) -> Result<(resources::Resource, u64, u64)> {
    let (plan, limit, name) = if let Some(id) = key.strip_prefix("plan:") {
        let plan = doc.customer_plans.iter().find(|p| p.id == id).context("客户套餐不存在")?;
        (plan, plan.monthly_gib, plan.name.clone())
    } else {
        let (id, member_id) = key.strip_prefix("member:").and_then(|s| s.split_once(':')).context("成员额度标识无效")?;
        let plan = doc.customer_plans.iter().find(|p| p.id == id).context("客户套餐不存在")?;
        let member = plan.members.iter().find(|m| m.id == member_id).context("套餐成员不存在")?;
        (plan, member.monthly_gib.unwrap_or(plan.monthly_gib), format!("{} / {}", plan.name, member.name))
    };
    let rental = doc.rentals.get(&plan.key()).context("套餐尚未配置租期")?;
    ensure!(rental.started_at > 0 && at >= rental.started_at && (rental.expires_at == 0 || at < rental.expires_at), "套餐尚未开通或已到期");
    let (cycle, end) = crate::rental::cycle(rental.started_at, at);
    let end = if rental.expires_at > 0 { end.min(rental.expires_at) } else { end };
    Ok((resources::Resource { id: key.into(), name, monthly_gib: Some(limit), ..Default::default() }, cycle, end))
}
pub fn exhausted(doc: &Document, line: &str, at: u64) -> bool {
    budgets(doc, line).iter().any(|key| {
        let Ok((budget, cycle, _)) = budget(doc, key, at) else { return false; };
        doc.customer_ledgers.get(key).is_some_and(|ledger| ledger.cycle == cycle
            && ledger.allocations.values().fold(0u64, |sum, allocation| sum.saturating_add(allocation.used)) >= (budget.monthly_gib.unwrap() * 1073741824.0) as u64)
    })
}

pub fn validate(doc: &Document, plan: &Plan, previous: Option<&Plan>) -> Result<()> {
    uuid::Uuid::parse_str(&plan.id).context("套餐标识无效")?;
    ensure!(!plan.name.trim().is_empty() && plan.name.len() <= 120, "套餐名称须为 1–120 字节");
    ensure!(doc.customers.iter().any(|c| c.id == plan.customer_id), "请选择已有客户");
    ensure!(plan.monthly_gib.is_finite() && plan.monthly_gib > 0.0 && plan.monthly_gib <= 1e9, "套餐共享额度须为正数");
    ensure!(!plan.members.is_empty() && plan.members.len() <= 500, "套餐须有 1–500 名成员");
    let at = now();
    if let Some(old) = previous {
        let key = old.key();
        let ever_billed = doc.rentals.get(&key).is_some_and(|r| r.started_at > 0)
            || doc.payments.iter().any(|p| p.line_id == key);
        if ever_billed {
            ensure!(old.customer_id == plan.customer_id, "已开通套餐不能直接转给另一位客户");
        }
        let active_lease = doc
            .rentals
            .get(&key)
            .is_some_and(|r| r.started_at > 0 && (r.expires_at == 0 || r.expires_at > at));
        if active_lease {
            for old_id in old.lines() {
                if !plan.lines().any(|id| id == old_id) {
                    let disabled = doc.lines.iter().find(|l| l.id == *old_id).is_none_or(|l| !l.enabled);
                    ensure!(disabled, "启用中的已开通套餐线路不能直接移出；请先停用该线路后再解绑");
                }
            }
        }
    }
    let mut member_ids = BTreeSet::new();
    let mut lines = BTreeSet::new();
    for member in &plan.members {
        uuid::Uuid::parse_str(&member.id).context("成员标识无效")?;
        ensure!(member_ids.insert(&member.id), "成员标识重复");
        ensure!(!member.name.trim().is_empty() && member.name.len() <= 120, "成员名称须为 1–120 字节");
        if let Some(limit) = member.monthly_gib { ensure!(limit.is_finite() && limit > 0.0 && limit <= plan.monthly_gib, "成员上限须为正数且不能超过套餐总额"); }
        ensure!(!member.line_ids.is_empty(), "每名成员至少关联一条线路");
        for id in &member.line_ids {
            ensure!(lines.insert(id), "一条线路不能同时属于多个成员");
            let line = doc.lines.iter().find(|l| l.id == *id).context("套餐线路不存在")?;
            ensure!(for_line(doc, id).is_none_or(|p| p.id == plan.id), "线路已属于其他套餐");
            if !previous.is_some_and(|p| p.lines().any(|old| old == id)) {
                ensure!(!doc.rentals.contains_key(id), "只能加入未绑定独立租约或其他套餐的空闲线路");
            }
            ensure!(!doc.lines.iter().any(|l| l.proxy_chain().iter().any(|r| r == &format!("line:{id}"))), "套餐线路不能作为其他线路的链式出口，以免重复记账");
            line.hops.first().and_then(|h| doc.nodes.iter().find(|n| n.id == h.node_id)).context("套餐线路缺少入口节点")?;
        }
    }
    let anchor = doc.rentals.get(&plan.key()).map(|r| r.started_at).unwrap_or(0);
    let cycle = crate::rental::cycle(anchor, at).0;
    for (key, limit) in std::iter::once((plan.key(), plan.monthly_gib)).chain(plan.members.iter().filter_map(|m| m.monthly_gib.map(|g| (member_key(plan, m), g)))) {
        let reserved = doc.customer_ledgers.get(&key).filter(|l| l.cycle == cycle).map(|l| l.allocations.values().fold(0u64, |sum, a| sum.saturating_add(a.granted))).unwrap_or(0);
        ensure!((limit * 1073741824.0) as u64 >= reserved, "新上限不能低于本周期已授权额度，包含离线入口持有的预留");
    }
    Ok(())
}

pub fn current_ledger<'a>(doc: &'a Document, key: &str, rental: Option<&Rental>, at: u64) -> Option<&'a resources::Ledger> {
    let cycle = rental.map(|r| crate::rental::cycle(r.started_at, at).0).unwrap_or(0);
    doc.customer_ledgers.get(key).filter(|l| l.cycle == cycle)
}

pub fn view(doc: &Document, at: u64) -> Vec<Value> {
    doc.customer_plans.iter().map(|plan| {
        let key = plan.key();
        let rental = doc.rentals.get(&key);
        let usage = |budget_key: &str| {
            let ledger = current_ledger(doc, budget_key, rental, at);
            json!({"used":ledger.map(|l| l.allocations.values().fold(0u64, |sum, a| sum.saturating_add(a.used))).unwrap_or(0),
                "reserved":ledger.map(|l| l.allocations.values().fold(0u64, |sum, a| sum.saturating_add(a.granted))).unwrap_or(0)})
        };
        let ledger = current_ledger(doc, &key, rental, at);
        let mut by_node: BTreeMap<&str, (u64, u64)> = BTreeMap::new();
        for id in plan.lines().filter_map(|id| {
            doc.applied_lines.iter().find(|l| &l.id == id).or_else(|| doc.lines.iter().find(|l| &l.id == id))?
                .hops.first().map(|h| h.node_id.as_str())
        }) {
            by_node.entry(id).or_insert((0, 0));
        }
        if let Some(l) = ledger {
            for (k, a) in &l.allocations {
                let node_id = k.split_once(':').map_or(k.as_str(), |(n, _)| n);
                let entry = by_node.entry(node_id).or_insert((0, 0));
                entry.0 = entry.0.saturating_add(a.granted);
                entry.1 = entry.1.saturating_add(a.used);
            }
        }
        let allocations: Vec<_> = by_node.into_iter().map(|(id, (granted, used))| {
            let name = doc.nodes.iter().find(|n| n.id == id).map_or(id, |n| n.name.as_str());
            json!({"node_id":id,"node_name":name,"granted":granted,"used":used,"reserved":granted.saturating_sub(used)})
        }).collect();
        let query_link_exists = doc.customer_query_tokens.contains_key(&key);
        json!({"id":plan.id,"name":plan.name,"customer_id":plan.customer_id,"monthly_gib":plan.monthly_gib,"usage":usage(&key),
            "allocations":allocations,"members":plan.members.iter().map(|m| {
                let mkey = member_key(plan, m);
                json!({"id":m.id,"name":m.name,"line_ids":m.line_ids,"monthly_gib":m.monthly_gib,"usage":usage(&mkey),
                    "query_link_exists":doc.customer_query_tokens.contains_key(&mkey)})
            }).collect::<Vec<_>>(),
            "rental":rental.map(|r| crate::rental::rental_summary(r, &Limits::default(), at, query_link_exists))})
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (Document, Plan) {
        let plan = Plan { id: id(), name: "团队".into(), customer_id: "c".into(), monthly_gib: 1.0,
            members: vec![Member { id: id(), name: "成员".into(), line_ids: vec!["a".into(), "b".into()], monthly_gib: Some(0.5) }] };
        let mut doc = Document::default();
        doc.customers.push(Customer { id:"c".into(), name:"客户".into(), contact:String::new(), notes:String::new() });
        for name in ["a", "b"] {
            doc.lines.push(serde_json::from_value(json!({"id":name,"name":name,"kind":"vless","enabled":true,"hops":[{"node_id":name,"port":443,"uuid":"existing-credential"}]})).unwrap());
            doc.nodes.push(serde_json::from_value(json!({"id":name,"name":name,"host":"192.0.2.1","token_hash":"test",
                "reality":{"target":"","server_name":"","private_key":"","public_key":"","short_id":""},
                "desired":{"revision":"r","config":{"_chain":[{"resource_ids":[plan.key(),member_key(&plan,&plan.members[0])]}]}}})).unwrap());
        }
        (doc, plan)
    }
    #[test]
    fn batch5_allocations_include_unused_entries_and_offline_grants_without_double_counting() {
        let (mut doc, p) = fixture();
        let key = p.key();
        doc.rentals.insert(key.clone(), Rental {started_at:100, ..Default::default()});
        doc.customer_ledgers.insert(key, resources::Ledger {cycle:100, allocations:[
            ("a:epoch-1".into(), resources::Allocation {granted:60,used:15,..Default::default()}),
            ("a:epoch-2".into(), resources::Allocation {granted:40,used:10,..Default::default()}),
            ("old:epoch-1".into(), resources::Allocation {granted:40,used:40,..Default::default()})].into(),..Default::default()});
        doc.customer_plans.push(p);
        let v = &view(&doc, 120)[0];
        assert_eq!(v["allocations"], json!([
            {"node_id":"a","node_name":"a","granted":100,"used":25,"reserved":75},
            {"node_id":"b","node_name":"b","granted":0,"used":0,"reserved":0},
            {"node_id":"old","node_name":"old","granted":40,"used":40,"reserved":0}]));
        assert_eq!(v["usage"],json!({"used":65,"reserved":140}));
    }

    #[test]
    fn existing_entitlements_are_not_merged_and_draft_or_disabled_lines_can_unbind() {
        let (mut doc, plan) = fixture();
        validate(&doc, &plan, None).unwrap();
        doc.rentals.insert("a".into(), Rental::default());
        assert!(validate(&doc, &plan, None).is_err());
        doc.rentals.clear();
        // Published idle lines ARE allowed into a plan.
        doc.applied_lines.push(doc.lines[0].clone());
        validate(&doc, &plan, None).unwrap();
        let mut repeated = plan.clone();
        repeated.members.push(Member { id:id(), name:"第二人".into(), line_ids:vec!["a".into()], monthly_gib:None });
        assert!(validate(&doc, &repeated, None).is_err());

        // Draft plan (unstarted) allows freely removing a line.
        let mut shrunk = plan.clone();
        shrunk.members[0].line_ids = vec!["a".into()];
        validate(&doc, &shrunk, Some(&plan)).unwrap();

        // Started plan blocks removing an enabled line, but allows unbinding a disabled line.
        doc.rentals.insert(plan.key(), Rental { customer_id: "c".into(), started_at: 100, expires_at: 200, ..Default::default() });
        validate(&doc, &shrunk, Some(&plan)).unwrap();
        let active_end = now() + 3600;
        doc.rentals.insert(plan.key(), Rental { customer_id: "c".into(), started_at: 100, expires_at: active_end, ..Default::default() });
        assert!(validate(&doc, &shrunk, Some(&plan)).is_err());
        doc.lines[1].enabled = false;
        validate(&doc, &shrunk, Some(&plan)).unwrap();
    }
    #[test]
    fn customer_grants_share_one_ceiling_across_nodes_and_restart_epochs() {
        let (mut doc, plan) = fixture();
        let at = 1_800_000_000;
        doc.rentals.insert(plan.key(), Rental { customer_id:"c".into(), started_at:at-1, expires_at:at+100, ..Default::default() });
        doc.customer_plans.push(plan.clone());
        let mut request = resources::Request { resource:plan.key(), epoch:id(), cycle:0, used:0, want:16*1024*1024, preferred_want:None, customer_plan_version:1 };
        let first = resources::allocate(&mut doc,"a",&request,at).unwrap();
        request.epoch = id();
        let second = resources::allocate(&mut doc,"b",&request,at).unwrap();
        assert_eq!(first.cap + second.cap,32*1024*1024);
        assert_eq!(first.end,at+100);
        let mut restored: Document = serde_json::from_value(serde_json::to_value(&doc).unwrap()).unwrap();
        for _ in 0..100 { request.epoch=id(); resources::allocate(&mut restored,"a",&request,at).unwrap(); }
        assert_eq!(restored.customer_ledgers[&plan.key()].allocations.values().map(|a|a.granted).sum::<u64>(),1073741824);
        request.epoch=id();
        assert_eq!(resources::allocate(&mut restored,"b",&request,at).unwrap().cap,0);
        assert!(resources::allocate(&mut restored,"b",&request,at+100).is_err());
        assert!(restored.resources.ledgers.is_empty(), "客户与供应资源账本分开");
        request.resource=member_key(&plan,&plan.members[0]);
        for _ in 0..100 { request.epoch=id(); resources::allocate(&mut restored,"b",&request,at).unwrap(); }
        assert_eq!(restored.customer_ledgers[&request.resource].allocations.values().map(|a|a.granted).sum::<u64>(),536870912);
    }
    #[test]
    fn reserved_customer_credit_is_not_reported_as_consumed_quota() {
        let (mut doc, plan)=fixture();
        let at=now();
        let anchor=at-1;
        doc.rentals.insert(plan.key(),Rental {started_at:anchor,expires_at:at+100,..Default::default()});
        doc.customer_plans.push(plan.clone());
        doc.customer_ledgers.insert(plan.key(),resources::Ledger {cycle:anchor,end:at+100,
            allocations:[("node".into(),resources::Allocation {granted:1073741824,used:0,..Default::default()})].into(),..Default::default()});
        assert!(!exhausted(&doc,"a",at));
        doc.customer_ledgers.get_mut(&plan.key()).unwrap().allocations.get_mut("node").unwrap().used=1073741824;
        assert!(exhausted(&doc,"a",at));
        assert!(exhausted(&doc,"b",at));
    }
}
