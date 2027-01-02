-- Arrow Flight SQL fixture (GizmoSQL / DuckDB). Loaded at server start.
CREATE SCHEMA IF NOT EXISTS sales;
CREATE TABLE sales.customers (id INTEGER PRIMARY KEY, name VARCHAR NOT NULL, big BIGINT, amount DECIMAL(10, 2), created TIMESTAMP);
INSERT INTO sales.customers VALUES (1, 'Ada', 9007199254740993, 10.50, TIMESTAMP '2026-01-02 03:04:05'), (2, 'Linus', 2, NULL, NULL), (3, 'Grace', 3, 7.25, NULL);
CREATE VIEW sales.customer_names AS SELECT id, name FROM sales.customers;
