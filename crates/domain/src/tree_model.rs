//! A trained boosted-tree classifier, evaluated in fixed-point [`Decimal`].
//!
//! The model is *trained* elsewhere (the `ml` crate, in floating point) and *exported* here as
//! plain trees: each split compares one feature with a threshold, each leaf holds a weight, and
//! the margin of a row is the base score plus the leaf weights of every tree. The probability is
//! the logistic function of the margin. Evaluating it needs only this module, so a strategy can
//! decide with no floating point and with the same answer on every machine.
//!
//! A split sends a row left when `feature < threshold` and right otherwise, the rule of the
//! trainer. Rows here never hold a missing value, so a split has no missing branch.

use rust_decimal::{Decimal, MathematicalOps};
use serde::{Deserialize, Serialize};

use crate::error::DomainError;

/// The margin is clamped to this magnitude before the logistic function, which keeps the
/// exponential in range; a probability below 1e-13 or above 1 - 1e-13 carries no more meaning.
const MARGIN_LIMIT: i64 = 30;

/// One node of a tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TreeNode {
    /// A terminal node and its weight.
    Leaf {
        /// What the tree adds to the margin.
        weight: Decimal,
    },
    /// A test on one feature.
    Split {
        /// Index of the feature tested.
        feature: usize,
        /// Rows with `feature < threshold` go to `left`, the others to `right`.
        threshold: Decimal,
        /// Index of the node for rows that pass the test.
        left: usize,
        /// Index of the node for rows that fail it.
        right: usize,
    },
}

/// A decision tree: nodes by index, the root at 0.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tree {
    /// The nodes; a split points at nodes with a larger index than its own.
    pub nodes: Vec<TreeNode>,
}

impl Tree {
    fn validate(&self, n_features: usize) -> Result<(), DomainError> {
        if self.nodes.is_empty() {
            return Err(DomainError::InvalidModel("a tree has no nodes".to_string()));
        }
        for (index, node) in self.nodes.iter().enumerate() {
            if let TreeNode::Split {
                feature,
                left,
                right,
                ..
            } = node
            {
                if *feature >= n_features {
                    return Err(DomainError::InvalidModel(format!(
                        "node {index} tests feature {feature} of {n_features}"
                    )));
                }
                // Children after their parent: no cycle, every walk ends at a leaf.
                for child in [*left, *right] {
                    if child <= index || child >= self.nodes.len() {
                        return Err(DomainError::InvalidModel(format!(
                            "node {index} points at node {child}"
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    /// The weight of the leaf the row reaches.
    fn leaf_weight(&self, row: &[Decimal]) -> Decimal {
        let mut index = 0;
        loop {
            match self.nodes.get(index) {
                Some(TreeNode::Leaf { weight }) => return *weight,
                Some(TreeNode::Split {
                    feature,
                    threshold,
                    left,
                    right,
                }) => {
                    let value = row.get(*feature).copied().unwrap_or_default();
                    index = if value < *threshold { *left } else { *right };
                }
                // Unreachable for a validated tree; contributes nothing rather than looping.
                None => return Decimal::ZERO,
            }
        }
    }
}

/// The unvalidated shape of an ensemble, as it is stored.
#[derive(Deserialize)]
struct RawEnsemble {
    n_features: usize,
    base_score: Decimal,
    trees: Vec<Tree>,
}

/// A boosted-tree classifier: a base score and the trees that adjust it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawEnsemble")]
pub struct TreeEnsemble {
    n_features: usize,
    base_score: Decimal,
    trees: Vec<Tree>,
}

impl TryFrom<RawEnsemble> for TreeEnsemble {
    type Error = DomainError;

    fn try_from(raw: RawEnsemble) -> Result<Self, DomainError> {
        Self::new(raw.n_features, raw.base_score, raw.trees)
    }
}

impl TreeEnsemble {
    /// An ensemble over rows of `n_features` values; every tree is checked.
    pub fn new(
        n_features: usize,
        base_score: Decimal,
        trees: Vec<Tree>,
    ) -> Result<Self, DomainError> {
        if n_features == 0 {
            return Err(DomainError::InvalidModel("no features".to_string()));
        }
        for tree in &trees {
            tree.validate(n_features)?;
        }
        Ok(Self {
            n_features,
            base_score,
            trees,
        })
    }

    /// Width of the rows the model reads.
    pub fn n_features(&self) -> usize {
        self.n_features
    }

    /// The trees, in boosting order.
    pub fn trees(&self) -> &[Tree] {
        &self.trees
    }

    /// The raw score of a row: the base score plus the weight of its leaf in every tree.
    pub fn predict_margin(&self, row: &[Decimal]) -> Result<Decimal, DomainError> {
        if row.len() != self.n_features {
            return Err(DomainError::InvalidModel(format!(
                "the model reads {} features, the row has {}",
                self.n_features,
                row.len()
            )));
        }
        Ok(self.trees.iter().fold(self.base_score, |margin, tree| {
            margin + tree.leaf_weight(row)
        }))
    }

    /// The probability that the row is a positive example.
    pub fn predict_probability(&self, row: &[Decimal]) -> Result<Decimal, DomainError> {
        Ok(sigmoid(self.predict_margin(row)?))
    }
}

/// The logistic function, with the margin clamped to a range where the exponential is safe.
pub fn sigmoid(margin: Decimal) -> Decimal {
    let limit = Decimal::from(MARGIN_LIMIT);
    let clamped = margin.max(-limit).min(limit);
    Decimal::ONE / (Decimal::ONE + (-clamped).exp())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn leaf(weight: Decimal) -> TreeNode {
        TreeNode::Leaf { weight }
    }

    /// `x0 < 5 ? (x1 < 2 ? 0.4 : -0.3) : 0.9`
    fn tree() -> Tree {
        Tree {
            nodes: vec![
                TreeNode::Split {
                    feature: 0,
                    threshold: dec!(5),
                    left: 1,
                    right: 4,
                },
                TreeNode::Split {
                    feature: 1,
                    threshold: dec!(2),
                    left: 2,
                    right: 3,
                },
                leaf(dec!(0.4)),
                leaf(dec!(-0.3)),
                leaf(dec!(0.9)),
            ],
        }
    }

    fn ensemble() -> TreeEnsemble {
        TreeEnsemble::new(2, dec!(-0.5), vec![tree(), tree()]).unwrap()
    }

    #[test]
    fn a_row_follows_its_splits_and_the_margins_add_up() {
        let model = ensemble();
        // x0 < 5 and x1 < 2: 0.4 in both trees.
        assert_eq!(
            model.predict_margin(&[dec!(1), dec!(1)]).unwrap(),
            dec!(0.3)
        );
        // x0 < 5 and x1 >= 2: -0.3 twice.
        assert_eq!(
            model.predict_margin(&[dec!(1), dec!(2)]).unwrap(),
            dec!(-1.1)
        );
        // x0 >= 5 (the threshold itself goes right): 0.9 twice.
        assert_eq!(
            model.predict_margin(&[dec!(5), dec!(0)]).unwrap(),
            dec!(1.3)
        );
    }

    #[test]
    fn the_probability_is_the_logistic_of_the_margin() {
        let model = TreeEnsemble::new(1, Decimal::ZERO, vec![]).unwrap();
        let half = model.predict_probability(&[dec!(0)]).unwrap();
        assert_eq!(half, dec!(0.5));
        let high = sigmoid(dec!(2));
        assert!((high - dec!(0.8807970779778823)).abs() < dec!(0.000000001));
        assert!(sigmoid(dec!(-2)) + high - Decimal::ONE < dec!(0.000000001));
        // Extreme margins stay finite and ordered.
        assert!(sigmoid(dec!(1000)) < Decimal::ONE + dec!(0.000000001));
        assert!(sigmoid(dec!(-1000)) > Decimal::ZERO - dec!(0.000000001));
        assert!(sigmoid(dec!(1000)) > sigmoid(dec!(10)));
    }

    #[test]
    fn a_row_of_the_wrong_width_is_an_error() {
        assert!(ensemble().predict_margin(&[dec!(1)]).is_err());
        assert!(ensemble()
            .predict_probability(&[dec!(1), dec!(1), dec!(1)])
            .is_err());
    }

    #[test]
    fn malformed_trees_are_refused() {
        let cases = [
            // A child before its parent: a cycle.
            vec![TreeNode::Split {
                feature: 0,
                threshold: dec!(1),
                left: 0,
                right: 1,
            }],
            // A child out of range.
            vec![
                TreeNode::Split {
                    feature: 0,
                    threshold: dec!(1),
                    left: 1,
                    right: 9,
                },
                leaf(dec!(0)),
            ],
            // A feature out of range.
            vec![
                TreeNode::Split {
                    feature: 7,
                    threshold: dec!(1),
                    left: 1,
                    right: 2,
                },
                leaf(dec!(0)),
                leaf(dec!(0)),
            ],
            // No nodes.
            vec![],
        ];
        for nodes in cases {
            assert!(
                TreeEnsemble::new(2, Decimal::ZERO, vec![Tree { nodes }]).is_err(),
                "accepted a malformed tree"
            );
        }
        assert!(TreeEnsemble::new(0, Decimal::ZERO, vec![]).is_err());
    }

    #[test]
    fn it_round_trips_through_json_and_validates_on_load() {
        let model = ensemble();
        let json = serde_json::to_string(&model).unwrap();
        let back: TreeEnsemble = serde_json::from_str(&json).unwrap();
        assert_eq!(back, model);

        let broken = json.replace("\"left\":1", "\"left\":0");
        assert!(serde_json::from_str::<TreeEnsemble>(&broken).is_err());
    }
}
