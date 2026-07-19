//! Hardware-independent tactical mesh protocol behavior.

pub mod airtime;
pub mod frame;
pub mod link_score;
pub mod neighbor;
pub mod reliable_link;
pub mod sequence_window;

pub type NodeId = u16;
pub const BROADCAST_NODE: NodeId = u16::MAX;

pub(crate) const fn valid_unicast(node: NodeId) -> bool {
    node != 0 && node != BROADCAST_NODE
}
