//! Pagination support for repository queries
//!
//! Provides type-safe pagination with configurable limits to prevent OOM and slow queries.

#[cfg(verus_only)]
use vstd::prelude::*;

#[cfg(not(verus_only))]
use serde::{Deserialize, Serialize};

#[cfg(not(verus_only))]
use crate::{Error, Result};

/// Default page size for list queries
#[cfg_attr(verus_only, verus_verify)]
pub const DEFAULT_PAGE_SIZE: u32 = 20;

/// Maximum allowed page size to prevent OOM
#[cfg_attr(verus_only, verus_verify)]
pub const MAX_PAGE_SIZE: u32 = 100;

/// Minimum page number (1-indexed)
#[cfg_attr(verus_only, verus_verify)]
pub const MIN_PAGE: u32 = 1;

/// Maximum allowed offset to prevent full-scan `DoS` attacks.
///
/// Requests with `page * page_size > MAX_OFFSET` are rejected with an error.
/// At `MAX_PAGE_SIZE = 100` items per page this allows up to 1000 pages (100k items).
#[cfg_attr(verus_only, verus_verify)]
pub const MAX_OFFSET: u64 = 100_000;

fn page_count_to_u32_saturating(page_count: u64) -> u32 {
    u32::try_from(page_count).unwrap_or(u32::MAX)
}

/// Pagination parameters for list queries
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(verus_only), derive(Serialize, Deserialize))]
#[cfg_attr(verus_only, verus_verify)]
pub struct PageParams {
    /// Page number (1-indexed)
    pub page: u32,
    /// Number of items per page
    pub page_size: u32,
}

#[cfg_attr(verus_only, verus_verify)]
impl PageParams {
    /// Create pagination parameters with validation
    ///
    /// # Arguments
    /// * `page` - Page number (1-indexed), defaults to 1 if None
    /// * `page_size` - Items per page, defaults to `DEFAULT_PAGE_SIZE` if None, capped at `MAX_PAGE_SIZE`
    ///
    /// # Examples
    /// ```
    /// use synctv_core::models::PageParams;
    ///
    /// // Default pagination (page 1, 20 items)
    /// let params = PageParams::new(None, None);
    /// assert_eq!(params.page, 1);
    /// assert_eq!(params.page_size, 20);
    ///
    /// // Custom pagination
    /// let params = PageParams::new(Some(2), Some(50));
    /// assert_eq!(params.page, 2);
    /// assert_eq!(params.page_size, 50);
    ///
    /// // Exceeds max - capped at MAX_PAGE_SIZE
    /// let params = PageParams::new(Some(1), Some(200));
    /// assert_eq!(params.page_size, 100);
    /// ```
    #[must_use]
    #[cfg_attr(verus_only, verus_spec(result => ensures
        result.page as int == match page {
            None => MIN_PAGE as int,
            Some(requested) => vstd::math::max(MIN_PAGE as int, requested as int),
        },
        result.page_size as int == match page_size {
            None => DEFAULT_PAGE_SIZE as int,
            Some(requested) => vstd::math::max(1, vstd::math::min(MAX_PAGE_SIZE as int, requested as int)),
        },
        1 <= result.page,
        1 <= result.page_size <= MAX_PAGE_SIZE,
    ))]
    pub fn new(page: Option<u32>, page_size: Option<u32>) -> Self {
        let page = page.unwrap_or(MIN_PAGE).max(MIN_PAGE);
        let page_size = page_size
            .unwrap_or(DEFAULT_PAGE_SIZE)
            .clamp(1, MAX_PAGE_SIZE);

        Self { page, page_size }
    }

    /// Whether the offset stays inside the range a list query may scan.
    ///
    /// # Examples
    /// ```
    /// use synctv_core::models::PageParams;
    ///
    /// // Page 1001 with page_size 100 -> offset 100_000 -- accepted (equals MAX_OFFSET)
    /// assert!(PageParams::new(Some(1001), Some(100)).offset_allowed());
    ///
    /// // Page 1002 with page_size 100 -> offset 100_100 -- rejected
    /// assert!(!PageParams::new(Some(1002), Some(100)).offset_allowed());
    /// ```
    #[must_use]
    #[cfg_attr(verus_only, verus_spec(ok => requires self.page >= 1, ensures
        ok == ((self.page as int - 1) * self.page_size as int <= MAX_OFFSET as int),
    ))]
    pub const fn offset_allowed(&self) -> bool {
        self.offset() <= MAX_OFFSET
    }

    /// Validate that the computed offset is within the safe range.
    ///
    /// Returns `Err(Error::InvalidInput)` when `(page - 1) * page_size > MAX_OFFSET`
    /// to prevent expensive full-scan `DoS` attacks via extremely large page numbers.
    ///
    /// # Examples
    /// ```
    /// use synctv_core::models::PageParams;
    ///
    /// // Page 1002 with page_size 100 -> offset 100_100 -- rejected (exceeds MAX_OFFSET of 100_000)
    /// let params = PageParams::new(Some(1002), Some(100));
    /// assert!(params.validate().is_err());
    ///
    /// // Page 1001 with page_size 100 -> offset 100_000 -- accepted (equals MAX_OFFSET)
    /// let params = PageParams::new(Some(1001), Some(100));
    /// assert!(params.validate().is_ok());
    /// ```
    #[cfg(not(verus_only))]
    pub fn validate(&self) -> Result<()> {
        if !self.offset_allowed() {
            return Err(Error::InvalidInput(format!(
                "Requested offset {} exceeds the maximum allowed offset of {}. \
                 Use a smaller page number.",
                self.offset(),
                MAX_OFFSET
            )));
        }
        Ok(())
    }

    /// Calculate OFFSET for SQL query
    ///
    /// # Examples
    /// ```
    /// use synctv_core::models::PageParams;
    ///
    /// let params = PageParams::new(Some(1), Some(20));
    /// assert_eq!(params.offset(), 0);
    ///
    /// let params = PageParams::new(Some(2), Some(20));
    /// assert_eq!(params.offset(), 20);
    ///
    /// let params = PageParams::new(Some(3), Some(50));
    /// assert_eq!(params.offset(), 100);
    /// ```
    #[must_use]
    #[cfg_attr(verus_only, verus_spec(result => requires self.page >= 1, ensures
        result as int == (self.page as int - 1) * self.page_size as int,
    ))]
    pub const fn offset(&self) -> u64 {
        #[cfg(verus_only)]
        proof! {
            // Both factors come from u32 fields, so the product fits a u64.
            let page = self.page as int;
            let size = self.page_size as int;
            assert(page <= u32::MAX as int && size <= u32::MAX as int);
            assert((page - 1) * size <= u32::MAX as int * u32::MAX as int) by (nonlinear_arith)
                requires 0 <= page - 1, page - 1 <= u32::MAX as int, 0 <= size, size <= u32::MAX as int;
            assert(u64::MAX as int > u32::MAX as int * u32::MAX as int) by (compute_only);
        }
        (self.page as u64 - 1) * self.page_size as u64
    }

    /// Get LIMIT for SQL query
    #[must_use]
    #[cfg_attr(verus_only, verus_spec(result => ensures result as int == self.page_size as int))]
    pub const fn limit(&self) -> u64 {
        self.page_size as u64
    }

    /// Get LIMIT as i64 for SQLx query binding.
    #[cfg(not(verus_only))]
    pub fn limit_i64(&self) -> Result<i64> {
        i64::try_from(self.limit())
            .map_err(|_| Error::Internal("pagination limit exceeds i64::MAX".to_string()))
    }

    /// Get OFFSET as i64 for SQLx query binding.
    #[cfg(not(verus_only))]
    pub fn offset_i64(&self) -> Result<i64> {
        i64::try_from(self.offset())
            .map_err(|_| Error::Internal("pagination offset exceeds i64::MAX".to_string()))
    }
}

impl Default for PageParams {
    fn default() -> Self {
        Self::new(None, None)
    }
}

/// Paginated response containing items and metadata
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(verus_only), derive(Serialize, Deserialize))]
pub struct Page<T> {
    /// Items in current page
    pub items: Vec<T>,
    /// Total number of items across all pages
    pub total: u64,
    /// Current page number (1-indexed)
    pub page: u32,
    /// Number of items per page
    pub page_size: u32,
    /// Total number of pages
    pub total_pages: u32,
}

impl<T> Page<T> {
    /// Create a paginated response
    ///
    /// # Arguments
    /// * `items` - Items for the current page
    /// * `total` - Total count of items across all pages
    /// * `params` - Pagination parameters used for the query
    ///
    /// # Examples
    /// ```
    /// use synctv_core::models::{Page, PageParams};
    ///
    /// let params = PageParams::new(Some(1), Some(20));
    /// let items = vec![1, 2, 3];
    /// let page = Page::new(items, 100, params);
    ///
    /// assert_eq!(page.items.len(), 3);
    /// assert_eq!(page.total, 100);
    /// assert_eq!(page.total_pages, 5); // ceil(100 / 20)
    /// ```
    #[must_use]
    pub fn new(items: Vec<T>, total: u64, params: PageParams) -> Self {
        let total_pages = if params.page_size == 0 {
            0
        } else {
            let page_size = u64::from(params.page_size);
            let page_count = total.saturating_add(page_size - 1) / page_size;
            page_count_to_u32_saturating(page_count)
        };

        Self {
            items,
            total,
            page: params.page,
            page_size: params.page_size,
            total_pages,
        }
    }

    /// Check if there is a next page
    #[must_use]
    pub const fn has_next(&self) -> bool {
        self.page < self.total_pages
    }

    /// Check if there is a previous page
    #[must_use]
    pub const fn has_prev(&self) -> bool {
        self.page > 1
    }

    /// Get the next page number if available
    #[must_use]
    pub const fn next_page(&self) -> Option<u32> {
        if self.has_next() {
            Some(self.page + 1)
        } else {
            None
        }
    }

    /// Get the previous page number if available
    #[must_use]
    pub const fn prev_page(&self) -> Option<u32> {
        if self.has_prev() {
            Some(self.page - 1)
        } else {
            None
        }
    }

    /// Map the items to a different type
    ///
    /// Useful for converting between domain models and DTOs
    #[cfg(not(verus_only))]
    pub fn map<U, F>(self, f: F) -> Page<U>
    where
        F: FnMut(T) -> U,
    {
        Page {
            items: self.items.into_iter().map(f).collect(),
            total: self.total,
            page: self.page,
            page_size: self.page_size,
            total_pages: self.total_pages,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_params_normalize_input_and_keep_offsets_bounded() {
        for (page, page_size, expected) in [
            (
                None,
                None,
                PageParams {
                    page: MIN_PAGE,
                    page_size: DEFAULT_PAGE_SIZE,
                },
            ),
            (
                Some(3),
                Some(50),
                PageParams {
                    page: 3,
                    page_size: 50,
                },
            ),
            (
                Some(0),
                Some(0),
                PageParams {
                    page: MIN_PAGE,
                    page_size: 1,
                },
            ),
            (
                Some(1),
                Some(200),
                PageParams {
                    page: 1,
                    page_size: MAX_PAGE_SIZE,
                },
            ),
        ] {
            assert_eq!(PageParams::new(page, page_size), expected);
        }

        let params = PageParams::new(Some(5), Some(50));
        assert_eq!(params.offset(), 200);
        assert_eq!(params.limit(), 50);

        let large = PageParams::new(Some(u32::MAX), Some(20));
        assert_eq!(large.offset(), (u64::from(u32::MAX) - 1) * 20);
    }

    #[test]
    fn page_params_reject_offsets_past_limit() {
        assert!(PageParams::new(Some(1001), Some(100)).validate().is_ok());

        let error = PageParams::new(Some(1002), Some(100))
            .validate()
            .expect_err("offset past MAX_OFFSET should fail");
        assert!(matches!(error, Error::InvalidInput(_)));
    }

    #[test]
    fn page_metadata_tracks_boundaries() {
        let params = PageParams::new(Some(1), Some(20));
        let first = Page::new(vec![1, 2, 3], 101, params);

        assert_eq!(first.items, vec![1, 2, 3]);
        assert_eq!(first.total, 101);
        assert_eq!(first.page, 1);
        assert_eq!(first.page_size, 20);
        assert_eq!(first.total_pages, 6);
        assert!(first.has_next());
        assert!(!first.has_prev());
        assert_eq!(first.next_page(), Some(2));
        assert_eq!(first.prev_page(), None);

        let last = Page::new(vec![1], 100, PageParams::new(Some(5), Some(20)));
        assert!(!last.has_next());
        assert!(last.has_prev());
        assert_eq!(last.next_page(), None);
        assert_eq!(last.prev_page(), Some(4));

        let empty: Page<i32> = Page::new(vec![], 0, params);
        assert_eq!(empty.total_pages, 0);
    }

    #[test]
    fn test_page_map() {
        let params = PageParams::new(Some(1), Some(20));
        let page = Page::new(vec![1, 2, 3], 100, params);
        let mapped = page.map(|x| x * 2);

        assert_eq!(mapped.items, vec![2, 4, 6]);
        assert_eq!(mapped.total, 100);
        assert_eq!(mapped.page, 1);
    }
}
