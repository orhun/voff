CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, status TEXT NOT NULL, total_cents INTEGER NOT NULL, created_at TEXT NOT NULL);
CREATE TABLE order_lines (order_id INTEGER NOT NULL, product_id INTEGER NOT NULL, quantity INTEGER NOT NULL, unit_price_cents INTEGER NOT NULL);
CREATE TABLE invoices (id INTEGER PRIMARY KEY, order_id INTEGER UNIQUE NOT NULL, user_id INTEGER NOT NULL, amount_cents INTEGER NOT NULL, status TEXT NOT NULL, issued_at TEXT NOT NULL, due_date TEXT NOT NULL, paid_at TEXT);
