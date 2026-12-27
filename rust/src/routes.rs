//! Virtual-route normalization/validation ported from
//! `internal/config/routes.go` (`NormalizeRoute`, `ValidateRoute`,
//! `ValidateRoutes`, `NormalizeRoutes`, `EffectiveRoutes`,
//! `EffectiveStrategy`). Error strings mirror Go verbatim because the
//! admin API surfaces them (`Invalid routes: ...`, routes CRUD 400/409).

use crate::catalog::{RouteData, RouteExceptionData, RouteTargetData};

pub const STRATEGY_PRIORITY: &str = "priority";
pub const STRATEGY_ROUND_ROBIN: &str = "round_robin";
pub const STRATEGY_AUTO_POOL: &str = "auto_pool";
pub const FREE_MODE_MODEL: &str = "model";
pub const FREE_MODE_PROVIDER: &str = "provider";

pub fn is_auto_id(id: &str) -> bool {
    id.trim().eq_ignore_ascii_case("auto")
}

/// Returns true if a route ID or target model pattern contains glob wildcards (`*` or `?`).
pub fn has_wildcard(s: &str) -> bool {
    s.contains('*') || s.contains('?')
}

/// ASCII case-insensitive glob match where `*` matches zero or more characters
/// and `?` matches any single character.
pub fn wildcard_matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().map(|c| c.to_ascii_lowercase()).collect();
    let t: Vec<char> = text.chars().map(|c| c.to_ascii_lowercase()).collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Matches a target model pattern against a candidate model ID, checking both raw
/// and `google/`/`models/`-normalized forms (case-insensitive).
pub fn model_pattern_matches(pattern: &str, candidate: &str) -> bool {
    let pat = pattern.trim();
    let cand = candidate.trim();
    if pat.is_empty() || cand.is_empty() {
        return false;
    }
    if wildcard_matches(pat, cand) {
        return true;
    }
    let norm_pat = crate::modality::normalize_model_id(pat);
    let norm_cand = crate::modality::normalize_model_id(cand);
    wildcard_matches(&norm_pat, &norm_cand)
}

/// Returns true if `(provider, model)` matches any exception rule on a route target.
/// Empty `provider` matches any provider; empty `model` matches any model.
/// Model patterns support `*` and `?` wildcards and `google/`/`models/` normalization.
pub fn target_excludes(exceptions: &[RouteExceptionData], provider: &str, model: &str) -> bool {
    let prov_trim = provider.trim();
    let model_trim = model.trim();
    for exc in exceptions {
        let ep = exc.provider.trim();
        let em = exc.model.trim();
        if ep.is_empty() && em.is_empty() {
            continue;
        }
        let prov_ok = ep.is_empty() || ep.eq_ignore_ascii_case(prov_trim);
        let model_ok = em.is_empty() || model_pattern_matches(em, model_trim);
        if prov_ok && model_ok {
            return true;
        }
    }
    false
}

/// Number of literal (non-wildcard) characters in a pattern, used to prefer
/// more specific wildcard route IDs over broader ones.
pub fn wildcard_specificity(pattern: &str) -> usize {
    pattern.trim().chars().filter(|&c| c != '*' && c != '?').count()
}

/// Go `RouteConfig.IsEnabled`: auto is always enabled.
pub fn route_is_enabled(r: &RouteData) -> bool {
    is_auto_id(&r.id) || r.enabled
}

/// Go `RouteConfig.EffectiveStrategy`.
pub fn effective_strategy(id: &str, strategy: &str) -> String {
    let s = strategy.trim().to_lowercase();
    if is_auto_id(id) {
        match s.as_str() {
            STRATEGY_PRIORITY | STRATEGY_ROUND_ROBIN => s,
            _ => STRATEGY_AUTO_POOL.to_string(),
        }
    } else {
        match s.as_str() {
            STRATEGY_ROUND_ROBIN => STRATEGY_ROUND_ROBIN.to_string(),
            _ => STRATEGY_PRIORITY.to_string(),
        }
    }
}

/// Go `DefaultAutoRoute`.
pub fn default_auto_route() -> RouteData {
    RouteData {
        id: "auto".to_string(),
        description: String::new(),
        strategy: STRATEGY_AUTO_POOL.to_string(),
        enabled: true,
        min_context: 0,
        targets: Vec::new(),
    }
}

/// Go `NormalizeRoute`.
pub fn normalize_route(rc: &RouteData) -> RouteData {
    let id = rc.id.trim().to_string();
    let (id, enabled) = if is_auto_id(&id) {
        ("auto".to_string(), true)
    } else {
        (id, rc.enabled)
    };
    let strategy_raw = rc.strategy.trim().to_lowercase();
    let strategy = if strategy_raw.is_empty() {
        effective_strategy(&id, &strategy_raw)
    } else {
        strategy_raw
    };
    let mut targets = Vec::new();
    for t in &rc.targets {
        let model = t.model.trim().to_string();
        let route = t.route.trim().to_string();
        if model.is_empty() && route.is_empty() {
            continue;
        }
        let provider = t.provider.trim().to_string();
        let mut free_mode = t.free_mode.trim().to_lowercase();
        if !provider.is_empty() || !route.is_empty() {
            free_mode.clear();
        }
        let exceptions: Vec<RouteExceptionData> = t
            .exceptions
            .iter()
            .map(|e| RouteExceptionData {
                provider: e.provider.trim().to_string(),
                model: e.model.trim().to_string(),
            })
            .filter(|e| !e.provider.is_empty() || !e.model.is_empty())
            .collect();
        targets.push(RouteTargetData {
            provider,
            model,
            free_mode,
            route,
            enabled: t.enabled,
            exceptions,
        });
    }
    RouteData {
        id,
        description: rc.description.trim().to_string(),
        strategy,
        enabled,
        min_context: rc.min_context.max(0),
        targets,
    }
}

/// Go `ValidateRouteID`.
pub fn validate_route_id(id: &str) -> Result<(), String> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return Err("route id is required".to_string());
    }
    if trimmed.len() > 128 {
        return Err(format!("route id {trimmed:?} exceeds 128 characters"));
    }
    for r in trimmed.chars() {
        if r.is_whitespace() || (r as u32) < 33 || (r as u32) > 126 {
            return Err(format!(
                "route id {trimmed:?} must contain only printable non-whitespace ASCII characters"
            ));
        }
    }
    Ok(())
}

/// Go `ValidateRoute`.
pub fn validate_route(rc: &RouteData) -> Result<(), String> {
    let norm = normalize_route(rc);
    validate_route_id(&norm.id)?;
    if is_auto_id(&norm.id) {
        match norm.strategy.as_str() {
            STRATEGY_AUTO_POOL | STRATEGY_PRIORITY | STRATEGY_ROUND_ROBIN => {}
            _ => return Err(format!("invalid strategy {:?} for route {:?}", norm.strategy, norm.id)),
        }
    } else {
        match norm.strategy.as_str() {
            STRATEGY_PRIORITY | STRATEGY_ROUND_ROBIN => {}
            _ => {
                return Err(format!(
                    "invalid strategy {:?} for route {:?} (allowed: priority, round_robin)",
                    norm.strategy, norm.id
                ))
            }
        }
        if norm.targets.is_empty() {
            return Err(format!("route {:?} must specify at least one target model", norm.id));
        }
    }
    for t in &norm.targets {
        match t.free_mode.as_str() {
            "" | FREE_MODE_MODEL | FREE_MODE_PROVIDER => {}
            other => {
                return Err(format!(
                    "route {:?} target has invalid free_mode {:?} (allowed: model, provider)",
                    norm.id, other
                ))
            }
        }
        let route_ref = t.route.trim();
        let model = t.model.trim();
        if !route_ref.is_empty() && !model.is_empty() {
            return Err(format!(
                "route {:?} target cannot set both route {:?} and model {:?}",
                norm.id, route_ref, model
            ));
        }
        if !route_ref.is_empty() {
            if is_auto_id(route_ref) {
                return Err(format!("route {:?} target route cannot reference \"auto\"", norm.id));
            }
            if route_ref.eq_ignore_ascii_case(&norm.id) {
                return Err(format!(
                    "route {:?} references itself (route cycle: {} -> {})",
                    norm.id, norm.id, route_ref
                ));
            }
            continue;
        }
        if model.eq_ignore_ascii_case("auto") {
            return Err(format!("route {:?} target model cannot reference \"auto\"", norm.id));
        }
    }
    Ok(())
}

/// Duplicate check on the RAW list (Go `ValidateRoutes` duplicate branch),
/// used by POST /api/config so a duplicate id is a 400 naming the id.
pub fn find_duplicate_route_id(routes: &[RouteData]) -> Option<String> {
    let mut seen: Vec<String> = Vec::new();
    for rc in routes {
        let key = rc.id.trim().to_lowercase();
        if seen.contains(&key) {
            return Some(rc.id.trim().to_string());
        }
        seen.push(key);
    }
    None
}

/// Go `ValidateRoutes`: per-route validation, duplicate ids, unknown
/// nested references, auto references, and DFS cycle detection with the
/// cycle named. Root iteration follows input order (Go iterates a map,
/// so its cycle rotation is nondeterministic; message shape is the same).
pub fn validate_routes(routes: &[RouteData]) -> Result<(), String> {
    let mut seen: Vec<String> = Vec::new();
    for rc in routes {
        validate_route(rc)?;
        let key = rc.id.trim().to_lowercase();
        if seen.contains(&key) {
            return Err(format!("duplicate route id {:?}", rc.id.trim()));
        }
        seen.push(key);
    }

    // Normalized routes by lowercase id (last wins, like Go's map build).
    let mut by_lower: Vec<(String, RouteData)> = Vec::new();
    for rc in routes {
        let norm = normalize_route(rc);
        let key = norm.id.to_lowercase();
        if let Some(slot) = by_lower.iter_mut().find(|(k, _)| *k == key) {
            slot.1 = norm;
        } else {
            by_lower.push((key, norm));
        }
    }
    fn lookup<'a>(lower: &str, by_lower: &'a [(String, RouteData)]) -> Option<&'a RouteData> {
        by_lower.iter().rev().find(|(k, _)| k == lower).map(|(_, v)| v)
    }

    // Adjacency in input order: (from_lower, [to_lower...]).
    let mut graph: Vec<(String, Vec<String>)> = Vec::new();
    for rc in routes {
        let norm = normalize_route(rc);
        let from = norm.id.to_lowercase();
        let mut edges: Vec<String> = Vec::new();
        for t in &norm.targets {
            let route_ref = t.route.trim();
            if route_ref.is_empty() {
                continue;
            }
            let model = t.model.trim();
            if !model.is_empty() {
                return Err(format!(
                    "route {:?} target cannot set both route {:?} and model {:?}",
                    norm.id, route_ref, model
                ));
            }
            if is_auto_id(route_ref) {
                return Err(format!("route {:?} target route cannot reference \"auto\"", norm.id));
            }
            let to = route_ref.to_lowercase();
            if lookup(&to, &by_lower).is_none() {
                return Err(format!(
                    "route {:?} target references unknown route {:?}",
                    norm.id, route_ref
                ));
            }
            edges.push(to);
        }
        if let Some(slot) = graph.iter_mut().find(|(k, _)| *k == from) {
            slot.1.extend(edges);
        } else {
            graph.push((from, edges));
        }
    }

    if let Some(cycle) = find_route_cycle(&graph) {
        let names: Vec<String> = cycle
            .iter()
            .map(|key| lookup(key, &by_lower).map(|r| r.id.clone()).unwrap_or_else(|| key.clone()))
            .collect();
        return Err(format!("route reference cycle detected: {}", names.join(" -> ")));
    }
    Ok(())
}

fn find_route_cycle(graph: &[(String, Vec<String>)]) -> Option<Vec<String>> {
    // state: 0=white, 1=gray, 2=black (parallel to graph nodes)
    fn node_index(graph: &[(String, Vec<String>)], key: &str) -> Option<usize> {
        graph.iter().position(|(k, _)| k == key)
    }
    fn visit(
        graph: &[(String, Vec<String>)],
        state: &mut [u8],
        stack: &mut Vec<String>,
        node: usize,
        cycle: &mut Option<Vec<String>>,
    ) -> bool {
        state[node] = 1;
        stack.push(graph[node].0.clone());
        for next in graph[node].1.clone() {
            let Some(nidx) = node_index(graph, &next) else {
                continue;
            };
            match state[nidx] {
                1 => {
                    let start = stack.iter().position(|s| *s == next).unwrap_or(0);
                    let mut c: Vec<String> = stack[start..].to_vec();
                    c.push(next);
                    *cycle = Some(c);
                    return true;
                }
                0 => {
                    if visit(graph, state, stack, nidx, cycle) {
                        return true;
                    }
                }
                _ => {}
            }
        }
        stack.pop();
        state[node] = 2;
        false
    }
    let mut state = vec![0u8; graph.len()];
    let mut stack: Vec<String> = Vec::new();
    let mut cycle: Option<Vec<String>> = None;
    for i in 0..graph.len() {
        if state[i] == 0 && visit(graph, &mut state, &mut stack, i, &mut cycle) {
            return cycle;
        }
    }
    None
}

/// Go `NormalizeRoutes`: normalize each, drop empty ids, dedup by
/// lowercase id keeping the first.
pub fn normalize_routes(routes: &[RouteData]) -> Vec<RouteData> {
    let mut out: Vec<RouteData> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for rc in routes {
        let norm = normalize_route(rc);
        if norm.id.is_empty() {
            continue;
        }
        let key = norm.id.to_lowercase();
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        out.push(norm);
    }
    out
}

/// Go `Config.EffectiveRoutes`: built-in auto first (stored auto wins),
/// then custom routes in order.
pub fn effective_routes(routes: &[RouteData]) -> Vec<RouteData> {
    let mut auto_route = default_auto_route();
    let mut custom: Vec<RouteData> = Vec::new();
    for rc in routes {
        let norm = normalize_route(rc);
        if norm.id.is_empty() {
            continue;
        }
        if is_auto_id(&norm.id) {
            auto_route = norm;
            continue;
        }
        custom.push(norm);
    }
    let mut out = vec![auto_route];
    out.extend(custom);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(id: &str, targets: Vec<RouteTargetData>) -> RouteData {
        RouteData {
            id: id.into(),
            description: String::new(),
            strategy: "priority".into(),
            enabled: true,
            min_context: 0,
            targets,
        }
    }
    fn tgt_model(m: &str) -> RouteTargetData {
        RouteTargetData { provider: "p".into(), model: m.into(), free_mode: String::new(), route: String::new(), enabled: true, exceptions: Vec::new() }
    }
    fn tgt_route(r: &str) -> RouteTargetData {
        RouteTargetData { provider: String::new(), model: String::new(), free_mode: String::new(), route: r.into(), enabled: true, exceptions: Vec::new() }
    }

    #[test]
    fn self_cycle_named_like_go() {
        let routes = vec![route("oracle-cycle-self", vec![tgt_route("oracle-cycle-self")])];
        let err = validate_routes(&routes).unwrap_err();
        assert_eq!(
            err,
            "route \"oracle-cycle-self\" references itself (route cycle: oracle-cycle-self -> oracle-cycle-self)"
        );
    }

    #[test]
    fn indirect_cycle_named_like_go() {
        let routes = vec![
            route("oracle-cycle-a", vec![tgt_route("oracle-cycle-b")]),
            route("oracle-cycle-b", vec![tgt_route("oracle-cycle-a")]),
        ];
        let err = validate_routes(&routes).unwrap_err();
        assert!(err.starts_with("route reference cycle detected:"), "{err}");
        assert!(err.contains("oracle-cycle-a") && err.contains("oracle-cycle-b"), "{err}");
    }

    #[test]
    fn unknown_auto_and_duplicate_refs() {
        let err = validate_routes(&[route("oracle-bad-ref", vec![tgt_route("no-such-route")])]).unwrap_err();
        assert_eq!(err, "route \"oracle-bad-ref\" target references unknown route \"no-such-route\"");

        let err = validate_routes(&[route("r1", vec![tgt_route("auto")])]).unwrap_err();
        assert_eq!(err, "route \"r1\" target route cannot reference \"auto\"");

        let err = validate_routes(&[route("r1", vec![tgt_model("auto")])]).unwrap_err();
        assert_eq!(err, "route \"r1\" target model cannot reference \"auto\"");

        let dup = vec![
            route("dup", vec![tgt_model("m")]),
            route("dup", vec![tgt_model("m")]),
        ];
        assert_eq!(validate_routes(&dup).unwrap_err(), "duplicate route id \"dup\"");
        assert_eq!(find_duplicate_route_id(&dup), Some("dup".to_string()));
    }

    #[test]
    fn normalize_and_effective_routes() {
        let routes = vec![
            route("  MyRoute ", vec![tgt_model(" m1 "), RouteTargetData { provider: String::new(), model: String::new(), free_mode: String::new(), route: String::new(), enabled: true, exceptions: Vec::new() }]),
            route("auto", vec![]),
        ];
        let eff = effective_routes(&routes);
        assert_eq!(eff.len(), 2);
        assert_eq!(eff[0].id, "auto");
        assert_eq!(eff[1].id, "MyRoute");
        assert_eq!(eff[1].targets.len(), 1, "empty target dropped");
        assert_eq!(eff[1].targets[0].model, "m1");
        // Strategy defaults.
        assert_eq!(effective_strategy("r", ""), "priority");
        assert_eq!(effective_strategy("auto", ""), "auto_pool");
        assert_eq!(effective_strategy("auto", "round_robin"), "round_robin");
        assert_eq!(effective_strategy("r", "auto_pool"), "priority");
    }

    #[test]
    fn wildcard_matching_and_specificity() {
        assert!(has_wildcard("deepseek-*"));
        assert!(has_wildcard("claude-?"));
        assert!(!has_wildcard("deepseek-v4.1-flash"));

        assert!(wildcard_matches("*", "anything/at:all"));
        assert!(wildcard_matches("deepseek-v4.1-flash*", "DeepSeek-V4.1-Flash-1214"));
        assert!(wildcard_matches("*deepseek-v4.1-flash*free*", "utim/deepseek-v4.1-flash-1017-free"));
        assert!(wildcard_matches("*deepseek-v4.1-flash*free*", "deepseek-v4.1-flash:free"));
        assert!(wildcard_matches("claude-sonnet-4-?", "claude-sonnet-4-6"));
        assert!(!wildcard_matches("claude-sonnet-4-?", "claude-sonnet-4-10"));
        assert!(!wildcard_matches("deepseek/*free", "deepseek/deepseek-v4.1-flash-1214"));
        assert!(wildcard_matches("a**b", "ab"));
        assert!(wildcard_matches("a**b", "axxxb"));
        assert!(!wildcard_matches("a*b", "axxxc"));
        assert!(wildcard_matches("日本語-*", "日本語-v1"));

        assert!(model_pattern_matches("google/gemini-*", "models/gemini-2.5-flash"));
        assert!(!model_pattern_matches("", "gemini-2.5-flash"));
        assert!(wildcard_specificity("claude-sonnet-*") > wildcard_specificity("claude-*"));

        let excs = vec![
            RouteExceptionData { provider: "Vercel".into(), model: String::new() },
            RouteExceptionData { provider: String::new(), model: "*1017*".into() },
            RouteExceptionData { provider: "Util".into(), model: "utim/*free*".into() },
        ];
        assert!(target_excludes(&excs, "vercel", "any-model"));
        assert!(target_excludes(&excs, "orcarouter", "deepseek/v4.1-flash-1017-free"));
        assert!(target_excludes(&excs, "Util", "utim/deepseek-free"));
        assert!(!target_excludes(&excs, "orcarouter", "deepseek/v4.1-flash-1214-free"));
        assert!(!target_excludes(&excs, "Util", "other/model"));
    }
}
