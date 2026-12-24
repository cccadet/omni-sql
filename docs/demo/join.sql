-- Run in a tab of the DuckDB connection. revenue_by_region is the name given
-- to the copied result; targets comes from targets.csv.
SELECT
  s.region,
  s.revenue,
  t.target,
  s.revenue - t.target AS gap,
  ROUND(100.0 * s.revenue / t.target, 1) AS target_pct
FROM revenue_by_region AS s
JOIN targets AS t USING (region)
ORDER BY gap DESC;
