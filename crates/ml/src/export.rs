//! From the trained trees to the decimal model a strategy evaluates.
//!
//! The one place trained floating-point numbers become fixed-point: each split threshold and each
//! leaf weight is converted once, rounded to 15 significant digits. A threshold that came from a
//! feature value (itself a decimal of at most 15 digits) therefore comes back as that decimal, and
//! a row that sat on a split in training sits on it here too.

use domain::{Tree, TreeEnsemble, TreeNode};
use forust_ml::GradientBooster;
use rust_decimal::prelude::FromPrimitive;
use rust_decimal::Decimal;

use crate::dataset::MODEL_FEATURE_COUNT;
use crate::error::MlError;

fn decimal(value: f64, what: &str) -> Result<Decimal, MlError> {
    Decimal::from_f64(value)
        .ok_or_else(|| MlError::Export(format!("{what} {value} has no decimal")))
}

/// The trees the booster predicts with (after early stopping), as a decimal ensemble.
pub fn export_ensemble(booster: &GradientBooster) -> Result<TreeEnsemble, MlError> {
    let used = booster
        .prediction_iteration
        .unwrap_or(booster.trees.len())
        .min(booster.trees.len());
    let mut trees = Vec::with_capacity(used);
    for (t, source) in booster.trees[..used].iter().enumerate() {
        let mut nodes = Vec::with_capacity(source.nodes.len());
        for (i, node) in source.nodes.iter().enumerate() {
            if node.num != i {
                return Err(MlError::Export(format!(
                    "tree {t}: node {i} is numbered {}",
                    node.num
                )));
            }
            nodes.push(if node.is_leaf {
                TreeNode::Leaf {
                    weight: decimal(f64::from(node.weight_value), "leaf weight")?,
                }
            } else {
                if node.has_missing_branch() {
                    return Err(MlError::Export(format!(
                        "tree {t}: node {i} has a missing branch"
                    )));
                }
                TreeNode::Split {
                    feature: node.split_feature,
                    threshold: decimal(node.split_value, "threshold")?,
                    left: node.left_child,
                    right: node.right_child,
                }
            });
        }
        trees.push(Tree { nodes });
    }
    Ok(TreeEnsemble::new(
        MODEL_FEATURE_COUNT,
        decimal(booster.base_score, "base score")?,
        trees,
    )?)
}
