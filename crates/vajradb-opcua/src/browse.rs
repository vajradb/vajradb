//! `vajradb-opcua browse`: lists an OPC UA server's variables in the node-list format, chosen
//! and named by rules if given, and with `--metadata`, their descriptions and engineering units
//! as a tag metadata file.

use std::collections::{HashMap, HashSet};

use opcua::client::Session;
use opcua::types::{
    AttributeId, BrowseDescription, BrowseDirection, BrowseResult, BrowseResultMaskFlags,
    ByteString, EUInformation, NodeClass, NodeClassMask, NodeId, ObjectId, ReadValueId,
    ReferenceTypeId, TimestampsToReturn, Variant,
};
use vajradb_opcua::{Browsed, Rule};

/// Nodes asked about in one request.
const CHUNK: usize = 500;

/// A variable found by [`browse`]: its node id, its browse path below the root, the type
/// definition of each node on that path (null where the server gives none), and its DataType
/// (`None` if the server did not say).
pub struct Found {
    pub node: NodeId,
    pub path: Vec<String>,
    pub types: Vec<NodeId>,
    pub data_type: Option<NodeId>,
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
    let mut level = vec![(root.clone(), vec![], vec![])];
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
            let nodes = chunk.iter().map(|(n, _, _)| n);
            let results = references(session, nodes, hierarchical, INSTANCES).await?;
            for ((_, path, types), refs) in chunk.iter().zip(results) {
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
                    let mut types = types.clone();
                    let t = r.type_definition;
                    types.push(if t.server_index == 0 {
                        t.node_id
                    } else {
                        NodeId::null()
                    });
                    if r.node_class == NodeClass::Variable {
                        variables.push(Found {
                            node: node.clone(),
                            path: path.clone(),
                            types: types.clone(),
                            data_type: None,
                        });
                    }
                    next.push((node, path, types));
                }
            }
        }
        if stopped {
            break;
        }
        level = next;
    }
    let kinds = numeric(session, &variables).await?;
    let found = variables
        .into_iter()
        .zip(kinds)
        .filter(|(_, (number, _))| *number)
        .map(|(v, (_, data_type))| Found { data_type, ..v });
    Ok((found.collect(), stopped))
}

/// Objects and variables, for [`references`].
const INSTANCES: NodeClassMask = NodeClassMask::OBJECT.union(NodeClassMask::VARIABLE);

/// `rules` with each `type=` and `datatype=` widened to the subtypes of the type named, every
/// level down its forward HasSubtype references on the server. Each type named is read once,
/// and only those.
pub async fn subtypes(session: &Session, rules: &mut [Rule]) -> Result<(), String> {
    let mut cache: HashMap<NodeId, Vec<NodeId>> = HashMap::new();
    for set in rules
        .iter_mut()
        .flat_map(|r| [&mut r.type_definition, &mut r.data_type])
        .flatten()
    {
        let named = set[0].clone();
        if !cache.contains_key(&named) {
            let mut seen = HashSet::from([named.clone()]);
            let mut level = vec![named.clone()];
            let mut below = vec![];
            while !level.is_empty() {
                let subtype = ReferenceTypeId::HasSubtype;
                let types = NodeClassMask::OBJECT_TYPE
                    | NodeClassMask::VARIABLE_TYPE
                    | NodeClassMask::DATA_TYPE;
                let found = references(session, level.iter(), subtype, types).await?;
                level = found
                    .into_iter()
                    .flatten()
                    .filter(|r| r.node_id.server_index == 0)
                    .map(|r| r.node_id.node_id)
                    .filter(|n| seen.insert(n.clone()))
                    .collect();
                below.extend(level.iter().cloned());
            }
            cache.insert(named.clone(), below);
        }
        set.extend(cache[&named].iter().cloned());
    }
    Ok(())
}

/// The forward references of type `kind` (and its subtypes) of each node to nodes of the
/// classes in `classes`, every page of them (Browse, then BrowseNext while the server has more).
async fn references(
    session: &Session,
    nodes: impl Iterator<Item = &NodeId>,
    kind: ReferenceTypeId,
    classes: NodeClassMask,
) -> Result<Vec<Vec<opcua::types::ReferenceDescription>>, String> {
    let describe = |node: &NodeId| BrowseDescription {
        node_id: node.clone(),
        browse_direction: BrowseDirection::Forward,
        reference_type_id: kind.into(),
        include_subtypes: true,
        node_class_mask: classes.bits(),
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

/// For each variable, whether it may hold a number or a Boolean (its DataType is not known to
/// be anything else, and its ValueRank is not that of an array), and its DataType.
async fn numeric(
    session: &Session,
    variables: &[Found],
) -> Result<Vec<(bool, Option<NodeId>)>, String> {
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
            let data_type = match &pair[0].value {
                Some(Variant::NodeId(t)) => Some((**t).clone()),
                _ => None,
            };
            let number = data_type.as_ref().is_none_or(vajradb_opcua::maybe_number);
            // -1 scalar, -2 any, -3 scalar or one dimension; 0 and up are arrays.
            let scalar = !matches!(pair.get(1).and_then(|v| v.value.as_ref()), Some(Variant::Int32(r)) if *r >= 0);
            out.push((number && scalar, data_type));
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
        INSTANCES,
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

/// The variables of `found` to list, with their tags, sorted by tag: each one `rules` give a tag
/// ([`vajradb_opcua::choose`]; all of them under their browse path without rules), but for the
/// nodes in `known` (a node list); `_2`, `_3`, ... added to a tag already taken, in `known` too.
/// Each comes with its index in `found`.
pub fn tags(found: &[Found], rules: &[Rule], known: &[(NodeId, String)]) -> Vec<(String, usize)> {
    let known_nodes: HashSet<&NodeId> = known.iter().map(|(n, _)| n).collect();
    let mut tagged: Vec<(String, usize)> = found
        .iter()
        .enumerate()
        .filter(|(_, f)| !known_nodes.contains(&f.node))
        .filter_map(|(i, f)| {
            let node = Browsed {
                path: &f.path,
                types: &f.types,
                data_type: f.data_type.as_ref(),
            };
            Some((vajradb_opcua::choose(rules, &node)?, i))
        })
        .collect();
    tagged.sort();
    let mut used: HashSet<String> = known.iter().map(|(_, t)| t.clone()).collect();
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

/// The node list lines of `tagged` (from [`tags`]).
pub fn lines(found: &[Found], tagged: &[(String, usize)]) -> Vec<String> {
    tagged
        .iter()
        .map(|(tag, i)| format!("{}\t{tag}", found[*i].node))
        .collect()
}

/// The tag metadata file lines for `tagged` (from [`tags`]) and the [`about`] of `found`:
/// `tag<TAB>description<TAB>unit` for each variable with either, control characters (which
/// the catalog refuses) as spaces.
pub fn metadata_lines(about: &[About], tagged: &[(String, usize)]) -> Vec<String> {
    let clean = |s: &str| -> String {
        let s: String = s
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        s.trim().to_string()
    };
    tagged
        .iter()
        .filter_map(|(tag, i)| {
            let (d, u) = (clean(&about[*i].description), clean(&about[*i].unit));
            (!d.is_empty() || !u.is_empty()).then(|| format!("{tag}\t{d}\t{u}"))
        })
        .collect()
}
