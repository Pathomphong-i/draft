use super::graph::{MultiverseTimelineGraph, TimelineNodeType};

pub fn render_dot(graph: &MultiverseTimelineGraph) -> String {
    let mut out = String::new();
    out.push_str("digraph DraftMultiverse {\n");
    out.push_str("  rankdir=BT;\n");
    out.push_str("  compound=true;\n");
    out.push_str("  fontname=\"Helvetica,Arial,sans-serif\";\n");
    out.push_str(
        "  node [fontname=\"Helvetica,Arial,sans-serif\", fontsize=10, margin=\"0.12,0.06\"];\n",
    );
    out.push_str("  edge [fontname=\"Helvetica,Arial,sans-serif\", fontsize=9];\n\n");

    // Map dimension name -> DOT node ID (head commit node if present, else virtual dim node)
    let mut dim_dot_node: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();

    // Group nodes by dimension cluster
    for dim in &graph.dimensions {
        let safe_dim_id = sanitize_dot_id(&dim.name);
        let active_str = if dim.is_active { " (active)" } else { "" };
        out.push_str(&format!("  subgraph cluster_{} {{\n", safe_dim_id));
        out.push_str(&format!(
            "    label=\"{}{}\";\n",
            escape_str(&dim.name),
            active_str
        ));
        out.push_str("    style=\"rounded,filled\";\n");
        out.push_str("    color=\"#CBD5E1\";\n");
        out.push_str("    fillcolor=\"#F8FAFC\";\n\n");

        // Dimension virtual node if no commits
        if let Some(ref head_hex) = dim.head_commit {
            let short: String = head_hex.chars().take(7).collect();
            dim_dot_node.insert(
                dim.name.clone(),
                format!("node_{}", sanitize_dot_id(&short)),
            );
        } else {
            let virtual_id = format!("dim_{}", safe_dim_id);
            dim_dot_node.insert(dim.name.clone(), virtual_id.clone());
            out.push_str(&format!(
                "    \"{}\" [label=\"{} [unborn]\", shape=box, style=\"filled,rounded\", fillcolor=\"#E2E8F0\"];\n",
                virtual_id,
                escape_str(&dim.name)
            ));
        }

        // Commit nodes assigned to this dimension
        for node in &graph.nodes {
            if node.head_of_dimensions.iter().any(|d| d == &dim.name) {
                let shape = match node.node_type {
                    TimelineNodeType::Commit => {
                        "shape=ellipse, style=filled, fillcolor=\"#E2E8F0\""
                    }
                    TimelineNodeType::Root => "shape=ellipse, style=filled, fillcolor=\"#FEF08A\"",
                    TimelineNodeType::ForkPoint => {
                        "shape=diamond, style=filled, fillcolor=\"#FEF08A\""
                    }
                    TimelineNodeType::Merge => "shape=hexagon, style=filled, fillcolor=\"#BBF7D0\"",
                    TimelineNodeType::Convergence => {
                        "shape=hexagon, style=filled, fillcolor=\"#C084FC\""
                    }
                    TimelineNodeType::DirtyWorkspace => {
                        "shape=note, style=\"dashed,filled\", fillcolor=\"#FECDD3\""
                    }
                };
                let safe_node_id = sanitize_dot_id(&node.short_id);
                let label = format!(
                    "{}\\n{}",
                    escape_str(&node.short_id),
                    escape_str(&node.summary)
                );
                out.push_str(&format!(
                    "    \"node_{}\" [label=\"{}\", {}];\n",
                    safe_node_id, label, shape
                ));
            }
        }

        out.push_str("  }\n\n");
    }

    // Nodes not inside any dimension cluster
    for node in &graph.nodes {
        if node.head_of_dimensions.is_empty() {
            let shape = "shape=ellipse, style=filled, fillcolor=\"#E2E8F0\"";
            let safe_node_id = sanitize_dot_id(&node.short_id);
            let label = format!(
                "{}\\n{}",
                escape_str(&node.short_id),
                escape_str(&node.summary)
            );
            out.push_str(&format!(
                "  \"node_{}\" [label=\"{}\", {}];\n",
                safe_node_id, label, shape
            ));
        }
    }

    // Edges
    for edge in &graph.edges {
        if edge.edge_type == super::graph::TimelineEdgeType::EntangleLink {
            let src_id = dim_dot_node
                .get(&edge.source)
                .cloned()
                .unwrap_or_else(|| format!("dim_{}", sanitize_dot_id(&edge.source)));
            let tgt_id = dim_dot_node
                .get(&edge.target)
                .cloned()
                .unwrap_or_else(|| format!("dim_{}", sanitize_dot_id(&edge.target)));
            out.push_str(&format!(
                "  \"{}\" -> \"{}\" [color=\"#06B6D4\", style=dotted, dir=both, label=\"entangled\"];\n",
                src_id, tgt_id
            ));
            continue;
        }

        let src_short: String = edge.source.chars().take(7).collect();
        let tgt_short: String = edge.target.chars().take(7).collect();

        let style = match edge.edge_type {
            super::graph::TimelineEdgeType::CommitParent => "color=\"#64748B\"",
            super::graph::TimelineEdgeType::DimensionFork => {
                "color=\"#A855F7\", style=dashed, label=\"fork\""
            }
            super::graph::TimelineEdgeType::MergeInput => "color=\"#10B981\"",
            super::graph::TimelineEdgeType::LiveWorkspace => "color=\"#E11D48\", style=dashed",
            super::graph::TimelineEdgeType::EntangleLink => unreachable!(),
        };

        out.push_str(&format!(
            "  \"node_{}\" -> \"node_{}\" [{}];\n",
            sanitize_dot_id(&src_short),
            sanitize_dot_id(&tgt_short),
            style
        ));
    }

    // Dimension parent links if nodes are absent
    if graph.nodes.is_empty() {
        for dim in &graph.dimensions {
            if let Some(ref p) = dim.parent {
                out.push_str(&format!(
                    "  \"dim_{}\" -> \"dim_{}\" [style=dashed, label=\"forked\"];\n",
                    sanitize_dot_id(&dim.name),
                    sanitize_dot_id(p)
                ));
            }
        }
    }

    out.push_str("}\n");
    out
}

fn sanitize_dot_id(s: &str) -> String {
    let mut out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() || out.as_bytes()[0].is_ascii_digit() {
        out.insert(0, '_');
    }
    out
}

fn escape_str(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "")
}
