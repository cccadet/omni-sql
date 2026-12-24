-- Runs on PostgreSQL, MySQL, MariaDB, SQL Server and SQLite.
-- Fictional data; no tables are created or changed.
SELECT 'North' AS region, 125000 AS revenue
UNION ALL SELECT 'South', 84000
UNION ALL SELECT 'West', 112000
ORDER BY region;
