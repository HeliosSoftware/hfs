//! # FHIRPath Set Operations
//!
//! Implements set operations including `union()`, `intersect()`, and `exclude()` for collections.

use crate::distinct_functions::normalize_collection_result;
use crate::evaluator::{
    EvaluationContext, collection_item_count, items_are_equal, refuse_oversized_collection,
};
use helios_fhirpath_support::EvaluationError;
use helios_fhirpath_support::EvaluationResult;

/// Implements the FHIRPath `intersect` function
///
/// Syntax: collection.intersect(other : collection) : collection
///
/// Returns a collection containing items that appear in both the input and other collections.
/// The result has no duplicates and the order is undefined.
///
/// # Arguments
///
/// * `invocation_base` - The input collection
/// * `other_collection` - The collection to find common elements with
/// * `context` - The evaluation context
///
/// # Returns
///
/// * A collection containing only the elements that appear in both collections
///
/// # Examples
///
/// ```text
/// [1, 2, 3].intersect([2, 3, 4]) = [2, 3]
/// [1, 2, 3].intersect([4, 5, 6]) = []
/// [1, 2, 1].intersect([1, 2]) = [1, 2]
/// [].intersect([1, 2, 3]) = []
/// [1, 2, 3].intersect([]) = []
/// ```
/// Whether `items` holds an item equal ('=') to `item`. Each comparison made
/// is one step of the evaluation's work budget, which also reads its deadline.
pub(crate) fn holds_equal(
    items: &[EvaluationResult],
    item: &EvaluationResult,
    context: &EvaluationContext,
) -> Result<bool, EvaluationError> {
    let compared = items
        .iter()
        .position(|other| equal_helper(other, item, context));
    let steps = compared.map_or(items.len(), |found| found + 1);
    crate::work_budget::charge(u64::try_from(steps).unwrap_or(u64::MAX))?;
    Ok(compared.is_some())
}

pub fn intersect_function(
    invocation_base: &EvaluationResult,
    other_collection: &EvaluationResult,
    context: &EvaluationContext,
) -> Result<EvaluationResult, EvaluationError> {
    // If either input is empty, the intersection is empty
    if invocation_base == &EvaluationResult::Empty || other_collection == &EvaluationResult::Empty {
        return Ok(EvaluationResult::Empty);
    }

    // Convert inputs to Vec for processing
    let left_items = match invocation_base {
        EvaluationResult::Collection { items, .. } => items.clone(),
        single_item => vec![single_item.clone()],
    };

    let right_items = match other_collection {
        EvaluationResult::Collection { items, .. } => items.clone(),
        single_item => vec![single_item.clone()],
    };

    let mut intersection_items: Vec<EvaluationResult> = Vec::new();

    for left_item in &left_items {
        // Check if the left_item exists in the right_items (using equality '=')
        let exists_in_right = holds_equal(&right_items, left_item, context)?;

        // The result has no duplicates, also by '='.
        if exists_in_right && !holds_equal(&intersection_items, left_item, context)? {
            intersection_items.push(left_item.clone());
        }
    }

    // intersect() output order is not guaranteed by spec, so mark as undefined.
    Ok(normalize_collection_result(intersection_items, true))
}

/// Implements the FHIRPath `exclude` function
///
/// Syntax: collection.exclude(other : collection) : collection
///
/// Returns a collection containing all items from the input collection that are not in the other collection.
/// The result preserves order and duplicates from the input collection.
///
/// # Arguments
///
/// * `invocation_base` - The input collection
/// * `other_collection` - The collection of elements to exclude
/// * `context` - The evaluation context
///
/// # Returns
///
/// * A collection containing elements from the input that don't appear in the other collection
///
/// # Examples
///
/// ```text
/// [1, 2, 3].exclude([2, 3, 4]) = [1]
/// [1, 2, 3].exclude([4, 5, 6]) = [1, 2, 3]
/// [1, 2, 1].exclude([2]) = [1, 1]
/// [].exclude([1, 2, 3]) = []
/// [1, 2, 3].exclude([]) = [1, 2, 3]
/// ```
pub fn exclude_function(
    invocation_base: &EvaluationResult,
    other_collection: &EvaluationResult,
    context: &EvaluationContext,
) -> Result<EvaluationResult, EvaluationError> {
    // If invocation_base is empty, result is empty
    if invocation_base == &EvaluationResult::Empty {
        return Ok(EvaluationResult::Empty);
    }
    // If other_collection is empty, result is invocation_base
    if other_collection == &EvaluationResult::Empty {
        return Ok(invocation_base.clone());
    }

    // Convert inputs to Vec for processing
    let left_items = match invocation_base {
        EvaluationResult::Collection { items, .. } => items.clone(),
        single_item => vec![single_item.clone()],
    };

    let right_items = match other_collection {
        EvaluationResult::Collection { items, .. } => items.clone(),
        single_item => vec![single_item.clone()],
    };

    let mut result_items = Vec::new();
    for left_item in &left_items {
        // Check if the left_item exists in the right_items (using equality '=')
        let exists_in_right = holds_equal(&right_items, left_item, context)?;

        // Keep the item if it does NOT exist in the right collection
        if !exists_in_right {
            result_items.push(left_item.clone());
        }
    }

    // exclude() preserves order of the left operand.
    let input_was_unordered = matches!(
        invocation_base,
        EvaluationResult::Collection {
            has_undefined_order: true,
            type_info: None,
            ..
        }
    );

    Ok(normalize_collection_result(
        result_items,
        input_was_unordered,
    ))
}

/// Implements the FHIRPath `union` function
///
/// Syntax: collection.union(other : collection) : collection
///
/// Returns a collection containing all unique items from both the input and other collections.
/// The result has no duplicates and the order is undefined.
///
/// # Arguments
///
/// * `invocation_base` - The input collection
/// * `other_collection` - The collection to combine with
/// * `context` - The evaluation context
///
/// # Returns
///
/// * A collection containing all unique elements from both input collections
///
/// # Examples
///
/// ```text
/// [1, 2, 3].union([2, 3, 4]) = [1, 2, 3, 4]
/// [1, 2, 3].union([4, 5, 6]) = [1, 2, 3, 4, 5, 6]
/// [1, 2, 1].union([1, 2]) = [1, 2]
/// [].union([1, 2, 3]) = [1, 2, 3]
/// [1, 2, 3].union([]) = [1, 2, 3]
/// ```
pub fn union_function(
    invocation_base: &EvaluationResult,
    other_collection: &EvaluationResult,
    context: &EvaluationContext,
) -> Result<EvaluationResult, EvaluationError> {
    // Convert inputs to Vec for processing
    let left_items = match invocation_base {
        EvaluationResult::Collection { items, .. } => items.clone(),
        EvaluationResult::Empty => vec![],
        single_item => vec![single_item.clone()],
    };

    let right_items = match other_collection {
        EvaluationResult::Collection { items, .. } => items.clone(),
        EvaluationResult::Empty => vec![],
        single_item => vec![single_item.clone()],
    };

    let mut union_items: Vec<EvaluationResult> = Vec::new();

    // Add items from both collections, skipping any equal ('=') to one already added
    for item in left_items.into_iter().chain(right_items) {
        if !holds_equal(&union_items, &item, context)? {
            refuse_oversized_collection("union", union_items.len().saturating_add(1))?;
            union_items.push(item);
        }
    }

    // union() output order is not guaranteed by spec, so mark as undefined.
    Ok(normalize_collection_result(union_items, true))
}

/// Implements the FHIRPath `combine` function
///
/// Syntax: collection.combine(other : collection) : collection
///
/// Returns a collection containing all items from both the input and other collections.
/// The result preserves all items including duplicates, and the order is undefined.
///
/// # Arguments
///
/// * `invocation_base` - The input collection
/// * `other_collection` - The collection to combine with
/// * `context` - The evaluation context
///
/// # Returns
///
/// * A collection containing all elements from both collections
///
/// # Examples
///
/// ```text
/// [1, 2, 3].combine([2, 3, 4]) = [1, 2, 3, 2, 3, 4]
/// [1, 2, 3].combine([4, 5, 6]) = [1, 2, 3, 4, 5, 6]
/// [1, 2, 1].combine([1, 2]) = [1, 2, 1, 1, 2]
/// [].combine([1, 2, 3]) = [1, 2, 3]
/// [1, 2, 3].combine([]) = [1, 2, 3]
/// ```
pub fn combine_function(
    invocation_base: &EvaluationResult,
    other_collection: &EvaluationResult,
    preserve_order: bool,
    _context: &EvaluationContext,
) -> Result<EvaluationResult, EvaluationError> {
    refuse_oversized_collection(
        "combine",
        collection_item_count(invocation_base)
            .saturating_add(collection_item_count(other_collection)),
    )?;

    // Convert inputs to Vec for processing
    let left_items = match invocation_base {
        EvaluationResult::Collection { items, .. } => items.clone(),
        EvaluationResult::Empty => vec![],
        single_item => vec![single_item.clone()],
    };

    let right_items = match other_collection {
        EvaluationResult::Collection { items, .. } => items.clone(),
        EvaluationResult::Empty => vec![],
        single_item => vec![single_item.clone()],
    };

    // Concatenate the two vectors
    let mut combined_items = left_items;
    combined_items.extend(right_items);

    // When preserveOrder is true, the output order is defined (not undefined).
    Ok(normalize_collection_result(combined_items, !preserve_order))
}

/// Whether two items are the same under the `=` operator, which is how
/// `union()`, `intersect()` and `exclude()` compare items, complex values
/// included (#3448).
fn equal_helper(
    left: &EvaluationResult,
    right: &EvaluationResult,
    context: &EvaluationContext,
) -> bool {
    items_are_equal(left, right, context)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;

    #[test]
    fn test_intersect_basic() {
        // Create test collections
        let collection1 = EvaluationResult::Collection {
            items: vec![
                EvaluationResult::integer(1),
                EvaluationResult::integer(2),
                EvaluationResult::integer(3),
            ],
            has_undefined_order: false,
            type_info: None,
        };

        let collection2 = EvaluationResult::Collection {
            items: vec![
                EvaluationResult::integer(2),
                EvaluationResult::integer(3),
                EvaluationResult::integer(4),
            ],
            has_undefined_order: false,
            type_info: None,
        };

        // Create evaluation context
        let context = EvaluationContext::new_empty_with_default_version();

        // Test intersect
        let result = intersect_function(&collection1, &collection2, &context).unwrap();

        // Should return [2, 3] with undefined order (though we're not checking order here)
        // Since result may be in any order, we can't directly compare with a fixed expected collection
        match result {
            EvaluationResult::Collection {
                items,
                has_undefined_order,
                ..
            } => {
                assert_eq!(items.len(), 2);
                assert!(items.contains(&EvaluationResult::integer(2)));
                assert!(items.contains(&EvaluationResult::integer(3)));
                assert!(has_undefined_order); // Result should have undefined order
            }
            _ => panic!("Expected collection result"),
        }
    }

    #[test]
    fn test_intersect_no_common_elements() {
        // Create test collections
        let collection1 = EvaluationResult::Collection {
            items: vec![
                EvaluationResult::integer(1),
                EvaluationResult::integer(2),
                EvaluationResult::integer(3),
            ],
            has_undefined_order: false,
            type_info: None,
        };

        let collection2 = EvaluationResult::Collection {
            items: vec![
                EvaluationResult::integer(4),
                EvaluationResult::integer(5),
                EvaluationResult::integer(6),
            ],
            has_undefined_order: false,
            type_info: None,
        };

        // Create evaluation context
        let context = EvaluationContext::new_empty_with_default_version();

        // Test intersect
        let result = intersect_function(&collection1, &collection2, &context).unwrap();

        // Should return an empty collection
        assert_eq!(result, EvaluationResult::Empty);
    }

    #[test]
    fn test_intersect_with_duplicates() {
        // Create test collections
        let collection1 = EvaluationResult::Collection {
            items: vec![
                EvaluationResult::integer(1),
                EvaluationResult::integer(2),
                EvaluationResult::integer(2),
                EvaluationResult::integer(3),
            ],
            has_undefined_order: false,
            type_info: None,
        };

        let collection2 = EvaluationResult::Collection {
            items: vec![
                EvaluationResult::integer(2),
                EvaluationResult::integer(2),
                EvaluationResult::integer(3),
                EvaluationResult::integer(4),
            ],
            has_undefined_order: false,
            type_info: None,
        };

        // Create evaluation context
        let context = EvaluationContext::new_empty_with_default_version();

        // Test intersect
        let result = intersect_function(&collection1, &collection2, &context).unwrap();

        // Should return [2, 3] with undefined order (no duplicates in result)
        match result {
            EvaluationResult::Collection {
                items,
                has_undefined_order,
                ..
            } => {
                assert_eq!(items.len(), 2);
                assert!(items.contains(&EvaluationResult::integer(2)));
                assert!(items.contains(&EvaluationResult::integer(3)));
                assert!(has_undefined_order); // Result should have undefined order
            }
            _ => panic!("Expected collection result"),
        }
    }

    #[test]
    fn test_intersect_with_empty() {
        // Create test collections
        let collection = EvaluationResult::Collection {
            items: vec![
                EvaluationResult::integer(1),
                EvaluationResult::integer(2),
                EvaluationResult::integer(3),
            ],
            has_undefined_order: false,
            type_info: None,
        };

        let empty = EvaluationResult::Empty;

        // Create evaluation context
        let context = EvaluationContext::new_empty_with_default_version();

        // Test intersect with empty
        let result = intersect_function(&collection, &empty, &context).unwrap();

        // Should return empty
        assert_eq!(result, EvaluationResult::Empty);

        // Test empty intersect
        let result = intersect_function(&empty, &collection, &context).unwrap();

        // Should return empty
        assert_eq!(result, EvaluationResult::Empty);
    }

    #[test]
    fn test_exclude_basic() {
        // Create test collections
        let collection1 = EvaluationResult::Collection {
            items: vec![
                EvaluationResult::integer(1),
                EvaluationResult::integer(2),
                EvaluationResult::integer(3),
            ],
            has_undefined_order: false,
            type_info: None,
        };

        let collection2 = EvaluationResult::Collection {
            items: vec![
                EvaluationResult::integer(2),
                EvaluationResult::integer(3),
                EvaluationResult::integer(4),
            ],
            has_undefined_order: false,
            type_info: None,
        };

        // Create evaluation context
        let context = EvaluationContext::new_empty_with_default_version();

        // Test exclude
        let result = exclude_function(&collection1, &collection2, &context).unwrap();

        // Should return [1] preserving order
        let expected = EvaluationResult::integer(1); // Normalized to single value
        assert_eq!(result, expected);
    }

    #[test]
    fn test_exclude_no_common_elements() {
        // Create test collections
        let collection1 = EvaluationResult::Collection {
            items: vec![
                EvaluationResult::integer(1),
                EvaluationResult::integer(2),
                EvaluationResult::integer(3),
            ],
            has_undefined_order: false,
            type_info: None,
        };

        let collection2 = EvaluationResult::Collection {
            items: vec![
                EvaluationResult::integer(4),
                EvaluationResult::integer(5),
                EvaluationResult::integer(6),
            ],
            has_undefined_order: false,
            type_info: None,
        };

        // Create evaluation context
        let context = EvaluationContext::new_empty_with_default_version();

        // Test exclude
        let result = exclude_function(&collection1, &collection2, &context).unwrap();

        // Should return the entire first collection
        assert_eq!(result, collection1);
    }

    #[test]
    fn test_exclude_with_duplicates() {
        // Create test collections
        let collection1 = EvaluationResult::Collection {
            items: vec![
                EvaluationResult::integer(1),
                EvaluationResult::integer(2),
                EvaluationResult::integer(1),
                EvaluationResult::integer(3),
            ],
            has_undefined_order: false,
            type_info: None,
        };

        let collection2 = EvaluationResult::Collection {
            items: vec![EvaluationResult::integer(2), EvaluationResult::integer(3)],
            has_undefined_order: false,
            type_info: None,
        };

        // Create evaluation context
        let context = EvaluationContext::new_empty_with_default_version();

        // Test exclude
        let result = exclude_function(&collection1, &collection2, &context).unwrap();

        // Should return [1, 1] preserving order and duplicates
        let expected = EvaluationResult::Collection {
            items: vec![EvaluationResult::integer(1), EvaluationResult::integer(1)],
            has_undefined_order: false,
            type_info: None,
        };
        assert_eq!(result, expected);
    }

    #[test]
    fn test_exclude_with_empty() {
        // Create test collections
        let collection = EvaluationResult::Collection {
            items: vec![
                EvaluationResult::integer(1),
                EvaluationResult::integer(2),
                EvaluationResult::integer(3),
            ],
            has_undefined_order: false,
            type_info: None,
        };

        let empty = EvaluationResult::Empty;

        // Create evaluation context
        let context = EvaluationContext::new_empty_with_default_version();

        // Test exclude with empty (should return original collection)
        let result = exclude_function(&collection, &empty, &context).unwrap();

        // Should return the original collection
        assert_eq!(result, collection);

        // Test empty exclude
        let result = exclude_function(&empty, &collection, &context).unwrap();

        // Should return empty
        assert_eq!(result, EvaluationResult::Empty);
    }

    #[test]
    fn test_union_basic() {
        // Create test collections
        let collection1 = EvaluationResult::Collection {
            items: vec![
                EvaluationResult::integer(1),
                EvaluationResult::integer(2),
                EvaluationResult::integer(3),
            ],
            has_undefined_order: false,
            type_info: None,
        };

        let collection2 = EvaluationResult::Collection {
            items: vec![
                EvaluationResult::integer(3),
                EvaluationResult::integer(4),
                EvaluationResult::integer(5),
            ],
            has_undefined_order: false,
            type_info: None,
        };

        // Create evaluation context
        let context = EvaluationContext::new_empty_with_default_version();

        // Test union
        let result = union_function(&collection1, &collection2, &context).unwrap();

        // Should return [1, 2, 3, 4, 5] with undefined order
        match result {
            EvaluationResult::Collection {
                items,
                has_undefined_order,
                ..
            } => {
                assert_eq!(items.len(), 5);
                assert!(items.contains(&EvaluationResult::integer(1)));
                assert!(items.contains(&EvaluationResult::integer(2)));
                assert!(items.contains(&EvaluationResult::integer(3)));
                assert!(items.contains(&EvaluationResult::integer(4)));
                assert!(items.contains(&EvaluationResult::integer(5)));
                assert!(has_undefined_order); // Result should have undefined order
            }
            _ => panic!("Expected collection result"),
        }
    }

    #[test]
    fn test_union_with_duplicates() {
        // Create test collections
        let collection1 = EvaluationResult::Collection {
            items: vec![
                EvaluationResult::integer(1),
                EvaluationResult::integer(2),
                EvaluationResult::integer(2),
                EvaluationResult::integer(3),
            ],
            has_undefined_order: false,
            type_info: None,
        };

        let collection2 = EvaluationResult::Collection {
            items: vec![
                EvaluationResult::integer(2),
                EvaluationResult::integer(3),
                EvaluationResult::integer(3),
                EvaluationResult::integer(4),
            ],
            has_undefined_order: false,
            type_info: None,
        };

        // Create evaluation context
        let context = EvaluationContext::new_empty_with_default_version();

        // Test union
        let result = union_function(&collection1, &collection2, &context).unwrap();

        // Should return [1, 2, 3, 4] with undefined order (no duplicates)
        match result {
            EvaluationResult::Collection {
                items,
                has_undefined_order,
                ..
            } => {
                assert_eq!(items.len(), 4);
                assert!(items.contains(&EvaluationResult::integer(1)));
                assert!(items.contains(&EvaluationResult::integer(2)));
                assert!(items.contains(&EvaluationResult::integer(3)));
                assert!(items.contains(&EvaluationResult::integer(4)));
                assert!(has_undefined_order); // Result should have undefined order
            }
            _ => panic!("Expected collection result"),
        }
    }

    #[test]
    fn test_union_with_empty() {
        // Create test collections
        let collection = EvaluationResult::Collection {
            items: vec![
                EvaluationResult::integer(1),
                EvaluationResult::integer(2),
                EvaluationResult::integer(3),
            ],
            has_undefined_order: false,
            type_info: None,
        };

        let empty = EvaluationResult::Empty;

        // Create evaluation context
        let context = EvaluationContext::new_empty_with_default_version();

        // Test union with empty
        let result = union_function(&collection, &empty, &context).unwrap();

        // Result should have the same elements as collection, but with undefined order
        match result {
            EvaluationResult::Collection {
                items,
                has_undefined_order,
                ..
            } => {
                assert_eq!(items.len(), 3);
                assert!(items.contains(&EvaluationResult::integer(1)));
                assert!(items.contains(&EvaluationResult::integer(2)));
                assert!(items.contains(&EvaluationResult::integer(3)));
                assert!(has_undefined_order); // Result should have undefined order
            }
            _ => panic!("Expected collection result"),
        }

        // Test empty union
        let result = union_function(&empty, &collection, &context).unwrap();

        // Result should have the same elements as collection, but with undefined order
        match result {
            EvaluationResult::Collection {
                items,
                has_undefined_order,
                ..
            } => {
                assert_eq!(items.len(), 3);
                assert!(items.contains(&EvaluationResult::integer(1)));
                assert!(items.contains(&EvaluationResult::integer(2)));
                assert!(items.contains(&EvaluationResult::integer(3)));
                assert!(has_undefined_order); // Result should have undefined order
            }
            _ => panic!("Expected collection result"),
        }
    }

    #[test]
    fn test_combine_basic() {
        // Create test collections
        let collection1 = EvaluationResult::Collection {
            items: vec![
                EvaluationResult::integer(1),
                EvaluationResult::integer(2),
                EvaluationResult::integer(3),
            ],
            has_undefined_order: false,
            type_info: None,
        };

        let collection2 = EvaluationResult::Collection {
            items: vec![
                EvaluationResult::integer(4),
                EvaluationResult::integer(5),
                EvaluationResult::integer(6),
            ],
            has_undefined_order: false,
            type_info: None,
        };

        // Create evaluation context
        let context = EvaluationContext::new_empty_with_default_version();

        // Test combine
        let result = combine_function(&collection1, &collection2, false, &context).unwrap();

        // Should return [1, 2, 3, 4, 5, 6] with undefined order
        match result {
            EvaluationResult::Collection {
                items,
                has_undefined_order,
                ..
            } => {
                assert_eq!(items.len(), 6);
                // Check items are included (order might vary)
                let mut found_count = 0;
                for i in 1..=6 {
                    if items.contains(&EvaluationResult::integer(i)) {
                        found_count += 1;
                    }
                }
                assert_eq!(found_count, 6);
                assert!(has_undefined_order); // Result should have undefined order
            }
            _ => panic!("Expected collection result"),
        }
    }

    #[test]
    fn test_combine_with_duplicates() {
        // Create test collections
        let collection1 = EvaluationResult::Collection {
            items: vec![
                EvaluationResult::integer(1),
                EvaluationResult::integer(2),
                EvaluationResult::integer(2),
            ],
            has_undefined_order: false,
            type_info: None,
        };

        let collection2 = EvaluationResult::Collection {
            items: vec![EvaluationResult::integer(2), EvaluationResult::integer(3)],
            has_undefined_order: false,
            type_info: None,
        };

        // Create evaluation context
        let context = EvaluationContext::new_empty_with_default_version();

        // Test combine
        let result = combine_function(&collection1, &collection2, false, &context).unwrap();

        // Should return [1, 2, 2, 2, 3] with undefined order
        match result {
            EvaluationResult::Collection {
                items,
                has_undefined_order,
                ..
            } => {
                assert_eq!(items.len(), 5);

                // Count occurrences of each number
                let mut count_1 = 0;
                let mut count_2 = 0;
                let mut count_3 = 0;

                for item in items {
                    match item {
                        EvaluationResult::Integer(1, _, _) => count_1 += 1,
                        EvaluationResult::Integer(2, _, _) => count_2 += 1,
                        EvaluationResult::Integer(3, _, _) => count_3 += 1,
                        _ => panic!("Unexpected item in collection"),
                    }
                }

                assert_eq!(count_1, 1);
                assert_eq!(count_2, 3);
                assert_eq!(count_3, 1);
                assert!(has_undefined_order); // Result should have undefined order
            }
            _ => panic!("Expected collection result"),
        }
    }

    #[test]
    fn test_combine_with_empty() {
        // Create test collections
        let collection = EvaluationResult::Collection {
            items: vec![
                EvaluationResult::integer(1),
                EvaluationResult::integer(2),
                EvaluationResult::integer(3),
            ],
            has_undefined_order: false,
            type_info: None,
        };

        let empty = EvaluationResult::Empty;

        // Create evaluation context
        let context = EvaluationContext::new_empty_with_default_version();

        // Test combine with empty
        let result = combine_function(&collection, &empty, false, &context).unwrap();

        // Result should have the same elements as collection, but with undefined order
        match result {
            EvaluationResult::Collection {
                items,
                has_undefined_order,
                ..
            } => {
                assert_eq!(items.len(), 3);
                assert!(items.contains(&EvaluationResult::integer(1)));
                assert!(items.contains(&EvaluationResult::integer(2)));
                assert!(items.contains(&EvaluationResult::integer(3)));
                assert!(has_undefined_order); // Result should have undefined order
            }
            _ => panic!("Expected collection result"),
        }

        // Test empty combine
        let result = combine_function(&empty, &collection, false, &context).unwrap();

        // Result should have the same elements as collection, but with undefined order
        match result {
            EvaluationResult::Collection {
                items,
                has_undefined_order,
                type_info: _,
            } => {
                assert_eq!(items.len(), 3);
                assert!(items.contains(&EvaluationResult::integer(1)));
                assert!(items.contains(&EvaluationResult::integer(2)));
                assert!(items.contains(&EvaluationResult::integer(3)));
                assert!(has_undefined_order); // Result should have undefined order
            }
            _ => panic!("Expected collection result"),
        }
    }

    #[test]
    fn test_equal_helper() {
        // Create evaluation context
        let context = EvaluationContext::new_empty_with_default_version();

        // Test basic equality
        assert!(equal_helper(
            &EvaluationResult::integer(1),
            &EvaluationResult::integer(1),
            &context
        ));
        assert!(!equal_helper(
            &EvaluationResult::integer(1),
            &EvaluationResult::integer(2),
            &context
        ));

        // Test different types
        assert!(!equal_helper(
            &EvaluationResult::integer(1),
            &EvaluationResult::string("1".to_string()),
            &context
        ));

        // Test Number equality (Integer and Decimal)
        assert!(equal_helper(
            &EvaluationResult::integer(1),
            &EvaluationResult::decimal(Decimal::from(1)),
            &context
        ));
        assert!(equal_helper(
            &EvaluationResult::decimal(Decimal::from(1)),
            &EvaluationResult::integer(1),
            &context
        ));

        // Test collections
        let collection1 = EvaluationResult::Collection {
            items: vec![EvaluationResult::integer(1), EvaluationResult::integer(2)],
            has_undefined_order: false,
            type_info: None,
        };

        let collection2 = EvaluationResult::Collection {
            items: vec![EvaluationResult::integer(1), EvaluationResult::integer(2)],
            has_undefined_order: true, // Different order flag
            type_info: None,
        };

        let collection3 = EvaluationResult::Collection {
            items: vec![EvaluationResult::integer(2), EvaluationResult::integer(1)],
            has_undefined_order: false,
            type_info: None,
        };

        // Collections with same items but different order flags are equal
        assert!(equal_helper(&collection1, &collection2, &context));
        // Collections with different item order are not equal
        assert!(!equal_helper(&collection1, &collection3, &context));

        // Test singleton collections
        let singleton = EvaluationResult::Collection {
            items: vec![EvaluationResult::integer(1)],
            has_undefined_order: false,
            type_info: None,
        };

        // Singleton collection equals its contained value
        assert!(equal_helper(
            &singleton,
            &EvaluationResult::integer(1),
            &context
        ));
        assert!(equal_helper(
            &EvaluationResult::integer(1),
            &singleton,
            &context
        ));
    }

    fn human_name(family: &str, given: &[&str], family_ext: bool) -> EvaluationResult {
        let mut family = EvaluationResult::fhir_string(family.to_string(), "string");
        if family_ext {
            let mut ext = std::collections::HashMap::new();
            ext.insert(
                "url".to_string(),
                EvaluationResult::fhir_string("http://example.org/ext".to_string(), "uri"),
            );
            ext.insert(
                "valueString".to_string(),
                EvaluationResult::fhir_string("x".to_string(), "string"),
            );
            family = family.with_primitive_element(helios_fhirpath_support::PrimitiveElement {
                extension: vec![EvaluationResult::typed_object(ext, "FHIR", "Extension")],
                ..Default::default()
            });
        }
        let mut map = std::collections::HashMap::new();
        map.insert("family".to_string(), family);
        if !given.is_empty() {
            map.insert(
                "given".to_string(),
                EvaluationResult::collection(
                    given
                        .iter()
                        .map(|g| EvaluationResult::fhir_string(g.to_string(), "string"))
                        .collect(),
                ),
            );
        }
        EvaluationResult::typed_object(map, "FHIR", "HumanName")
    }

    #[test]
    fn test_intersect_and_exclude_compare_complex_values() {
        let context = EvaluationContext::new_empty_with_default_version();
        let smith = human_name("Smith", &[], false);
        let smith_john = human_name("Smith", &["John"], false);
        let names = EvaluationResult::collection(vec![smith.clone(), smith_john.clone()]);

        let other_smith_john = human_name("Smith", &["John"], false);
        let result = intersect_function(&names, &other_smith_john, &context).unwrap();
        assert_eq!(result.count(), 1);
        assert!(equal_helper(&result, &smith_john, &context));

        let result = intersect_function(&names, &smith, &context).unwrap();
        assert_eq!(result.count(), 1);
        assert!(equal_helper(&result, &smith, &context));

        let result = exclude_function(&names, &smith, &context).unwrap();
        assert_eq!(result.count(), 1);
        assert!(equal_helper(&result, &smith_john, &context));

        let result = exclude_function(&names, &other_smith_john, &context).unwrap();
        assert_eq!(result.count(), 1);
        assert!(equal_helper(&result, &smith, &context));
    }

    #[test]
    fn test_set_operations_see_primitive_extensions() {
        let context = EvaluationContext::new_empty_with_default_version();
        let plain = human_name("Smith", &["John"], false);
        let extended = human_name("Smith", &["John"], true);
        assert!(!equal_helper(&plain, &extended, &context));

        let result = intersect_function(&plain, &extended, &context).unwrap();
        assert_eq!(result, EvaluationResult::Empty);

        let result = exclude_function(&plain, &extended, &context).unwrap();
        assert_eq!(result.count(), 1);

        let result = union_function(&plain, &extended, &context).unwrap();
        assert_eq!(result.count(), 2);

        let both = EvaluationResult::collection(vec![plain.clone(), plain.clone()]);
        let result = union_function(&both, &EvaluationResult::Empty, &context).unwrap();
        assert_eq!(result.count(), 1);
        let result = intersect_function(&both, &plain, &context).unwrap();
        assert_eq!(result.count(), 1);
    }
}
