//! `vajradb-opcua browse`: lists an OPC UA server's variables in the node-list format, and
//! with `--metadata`, their descriptions and engineering units as a tag metadata file.

use std::collections::HashSet;

use opcua::client::Session;
use opcua::types::{
    AttributeId, BrowseDescription, BrowseDirection, BrowseResult, BrowseResultMaskFlags,
    ByteString, EUInformation, NodeClass, NodeClassMask, NodeId, ObjectId, ReadValueId,
    ReferenceTypeId, TimestampsToReturn, Variant,
};

/// Nodes asked about in one request.
const CHUNK: usize = 500;

/// A variable found by [`browse`]: its node id and its browse path below the root.
pub struct Found {
    pub node: NodeId,
    pub path: Vec<String>,
}

/// The variables below `root`, breadth first along hierarchical references (not properties),
/// at most `depth` levels down and `max` nodes visited (variables and objects); `true` with them
/// if a limit stopped the browse: `max` nodes were visited, or nodes `depth` levels down were
/// not browsed (they may have no children). Each node is visited once, by its first path.
/// Variables whose data type the server says is not a number or a Boolean, and arrays, are
/// left out (see [`vajradb_opcua::maybe_number`]). The server's own `Server` object
/// (diagnostics) is not browsed unless it is the root.
pub async fn browse(
    session: &Session,
    root: &NodeId,
    depth: usize,
    max: usize,
) -> Result<(Vec<Found>, bool), String> {
    let server = NodeId::from(ObjectId::Server);
    let property = NodeId::from(ReferenceTypeId::HasProperty);
    let mut seen = HashSet::from([root.clone()]);
    let mut level = vec![(root.clone(), vec![])];
    let mut variables = vec![];
    let mut stopped = false;
    let mut down = 0;
    while !level.is_empty() {
        if down == depth {
            stopped = true;
            break;
        }
        down += 1;
        let mut next = vec![];
        for chunk in level.chunks(CHUNK) {
            if stopped {
                break;
            }
            let hierarchical = ReferenceTypeId::HierarchicalReferences;
            let results = references(session, chunk.iter().map(|(n, _)| n), hierarchical).await?;
            for ((_, path), refs) in chunk.iter().zip(results) {
                for r in refs {
                    let node = r.node_id.node_id;
                    if r.reference_type_id == property
                        || r.node_id.server_index != 0
                        || node == server
                        || !seen.insert(node.clone())
                    {
                        continue;
                    }
                    if seen.len() > max {
                        stopped = true;
                        break;
                    }
                    let mut path = path.clone();
                    path.push(r.browse_name.name.to_string());
                    if r.node_class == NodeClass::Variable {
                        variables.push(Found {
                            node: node.clone(),
                            path: path.clone(),
                        });
                    }
                    next.push((node, path));
                }
            }
        }
        if stopped {
            break;
        }
        level = next;
    }
    let numbers = numeric(session, &variables).await?;
    let found = variables.into_iter().zip(numbers).filter(|(_, n)| *n);
    Ok((found.map(|(v, _)| v).collect(), stopped))
}

/// The forward references of type `kind` (and its subtypes) of each node to objects and
/// variables, every page of them (Browse, then BrowseNext while the server has more).
async fn references(
    session: &Session,
    nodes: impl Iterator<Item = &NodeId>,
    kind: ReferenceTypeId,
) -> Result<Vec<Vec<opcua::types::ReferenceDescription>>, String> {
    let describe = |node: &NodeId| BrowseDescription {
        node_id: node.clone(),
        browse_direction: BrowseDirection::Forward,
        reference_type_id: kind.into(),
        include_subtypes: true,
        node_class_mask: (NodeClassMask::OBJECT | NodeClassMask::VARIABLE).bits(),
        result_mask: BrowseResultMaskFlags::all().bits(),
    };
    let mut out = vec![];
    for chunk in nodes.collect::<Vec<_>>().chunks(CHUNK) {
        let asked: Vec<_> = chunk.iter().map(|n| describe(n)).collect();
        let mut results = session
            .browse(&asked, 0, None)
            .await
            .map_err(|e| format!("browsing: {e}"))?;
        let start = out.len();
        out.extend(
            results
                .iter_mut()
                .map(|r| r.references.take().unwrap_or_default()),
        );
        // Pages still to come, by the index of their node in `out`.
        let mut pending: Vec<(usize, ByteString)> = continuations(start, &results);
        while !pending.is_empty() {
            let points: Vec<ByteString> = pending.iter().map(|(_, p)| p.clone()).collect();
            let mut more = session
                .browse_next(false, &points)
                .await
                .map_err(|e| format!("browsing: {e}"))?;
            for ((i, _), r) in pending.iter().zip(more.iter_mut()) {
                out[*i].extend(r.references.take().unwrap_or_default());
            }
            pending = pending
                .iter()
                .zip(&more)
                .filter(|(_, r)| !r.continuation_point.is_null())
                .map(|((i, _), r)| (*i, r.continuation_point.clone()))
                .collect();
        }
    }
    Ok(out)
}

fn continuations(start: usize, results: &[BrowseResult]) -> Vec<(usize, ByteString)> {
    results
        .iter()
        .enumerate()
        .filter(|(_, r)| !r.continuation_point.is_null())
        .map(|(i, r)| (start + i, r.continuation_point.clone()))
        .collect()
}

/// For each variable, whether it may hold a number or a Boolean: its DataType is not known to
/// be anything else, and its ValueRank is not that of an array.
async fn numeric(session: &Session, variables: &[Found]) -> Result<Vec<bool>, String> {
    let mut out = Vec::with_capacity(variables.len());
    for chunk in variables.chunks(CHUNK / 2) {
        let read: Vec<ReadValueId> = chunk
            .iter()
            .flat_map(|v| {
                [AttributeId::DataType, AttributeId::ValueRank].map(|a| ReadValueId {
                    node_id: v.node.clone(),
                    attribute_id: a as u32,
                    ..Default::default()
                })
            })
            .collect();
        let values = session
            .read(&read, TimestampsToReturn::Neither, 0.0)
            .await
            .map_err(|e| format!("reading data types: {e}"))?;
        for pair in values.chunks(2) {
            let number = match &pair[0].value {
                Some(Variant::NodeId(t)) => vajradb_opcua::maybe_number(t),
                _ => true,
            };
            // -1 scalar, -2 any, -3 scalar or one dimension; 0 and up are arrays.
            let scalar = !matches!(pair.get(1).and_then(|v| v.value.as_ref()), Some(Variant::Int32(r)) if *r >= 0);
            out.push(number && scalar);
        }
    }
    Ok(out)
}

/// What the server says about a variable: its description and its engineering unit (the
/// display name of its `EngineeringUnits` property), each empty if it has none.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct About {
    pub description: String,
    pub unit: String,
}

/// For each variable, its [`About`]: its Description attribute, and the value of a property
/// browsed by the name `EngineeringUnits`, an `EUInformation`. Anything the server does not
/// have, or sends in another form, is left empty.
pub async fn about(session: &Session, variables: &[Found]) -> Result<Vec<About>, String> {
    let mut out = vec![About::default(); variables.len()];
    let read = |nodes: Vec<(usize, NodeId)>, attribute: AttributeId| async move {
        let mut values = vec![];
        for chunk in nodes.chunks(CHUNK) {
            let ids: Vec<ReadValueId> = chunk
                .iter()
                .map(|(_, n)| ReadValueId {
                    node_id: n.clone(),
                    attribute_id: attribute as u32,
                    ..Default::default()
                })
                .collect();
            let got = session
                .read(&ids, TimestampsToReturn::Neither, 0.0)
                .await
                .map_err(|e| format!("reading {attribute:?}: {e}"))?;
            values.extend(
                chunk
                    .iter()
                    .map(|c| c.0)
                    .zip(got.into_iter().map(|d| d.value)),
            );
        }
        Ok::<_, String>(values)
    };
    let all = variables
        .iter()
        .map(|v| v.node.clone())
        .enumerate()
        .collect();
    for (i, v) in read(all, AttributeId::Description).await? {
        if let Some(Variant::LocalizedText(t)) = v {
            out[i].description = t.text.as_ref().to_string();
        }
    }
    let props = references(
        session,
        variables.iter().map(|v| &v.node),
        ReferenceTypeId::HasProperty,
    )
    .await?;
    let units = props.into_iter().enumerate().filter_map(|(i, refs)| {
        let r = refs
            .into_iter()
            .find(|r| r.browse_name.name.as_ref() == "EngineeringUnits")?;
        Some((i, r.node_id.node_id))
    });
    for (i, v) in read(units.collect(), AttributeId::Value).await? {
        if let Some(Variant::ExtensionObject(e)) = v
            && let Some(eu) = e.inner_as::<EUInformation>()
        {
            out[i].unit = eu.display_name.text.as_ref().to_string();
        }
    }
    Ok(out)
}

/// Each variable's tag, sorted, and its index in `found`: its browse path
/// ([`vajradb_opcua::tag_for`]), with `_2`, `_3`, ... added to a tag already taken.
fn tags(found: &[Found]) -> Vec<(String, usize)> {
    let mut tagged: Vec<(String, usize)> = found
        .iter()
        .enumerate()
        .map(|(i, f)| (vajradb_opcua::tag_for(&f.path), i))
        .collect();
    tagged.sort();
    let mut used = HashSet::new();
    tagged
        .into_iter()
        .map(|(tag, i)| {
            let (mut unique, mut n) = (tag.clone(), 1);
            while !used.insert(unique.clone()) {
                n += 1;
                unique = format!("{tag}_{n}");
            }
            (unique, i)
        })
        .collect()
}

/// The node list lines for `found`, sorted by tag (see [`tags`]).
pub fn lines(found: &[Found]) -> Vec<String> {
    tags(found)
        .into_iter()
        .map(|(tag, i)| format!("{}\t{tag}", found[i].node))
        .collect()
}

/// The tag metadata file lines for `found` and its [`about`], with the tags of [`lines`]:
/// `tag<TAB>description<TAB>unit` for each variable with either, control characters (which
/// the catalog refuses) as spaces.
pub fn metadata_lines(found: &[Found], about: &[About]) -> Vec<String> {
    let clean = |s: &str| -> String {
        let s: String = s
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        s.trim().to_string()
    };
    tags(found)
        .into_iter()
        .filter_map(|(tag, i)| {
            let (d, u) = (clean(&about[i].description), clean(&about[i].unit));
            (!d.is_empty() || !u.is_empty()).then(|| format!("{tag}\t{d}\t{u}"))
        })
        .collect()
}
