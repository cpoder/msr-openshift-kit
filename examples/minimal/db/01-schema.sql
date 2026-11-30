-- Runs once, when the PostgreSQL volume is empty (files run in name order; .sql, .sql.gz and .sh).
-- Use fictitious or anonymised data only.
CREATE SCHEMA IF NOT EXISTS demo;
CREATE TABLE IF NOT EXISTS demo.orders (
  id         serial PRIMARY KEY,
  reference  text NOT NULL UNIQUE,
  amount     numeric(12,2) NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now()
);
INSERT INTO demo.orders (reference, amount) VALUES ('ORD-0001', 120.50), ('ORD-0002', 89.90)
ON CONFLICT DO NOTHING;
