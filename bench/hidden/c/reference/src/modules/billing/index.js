const { check, now, EVENTS, publish } = require('../../shared/db');

function create(db) {
  const json = (i) => ({ ...i });
  return {
    issue(order) {
      const issued = new Date();
      const due = new Date(Date.UTC(issued.getUTCFullYear(), issued.getUTCMonth(), issued.getUTCDate() + 14)).toISOString().slice(0, 10);
      db.prepare("INSERT INTO invoices (order_id, user_id, amount_cents, status, issued_at, due_date, paid_at) VALUES (?, ?, ?, 'open', ?, ?, NULL)").run(
        order.id,
        order.user_id,
        order.total_cents,
        issued.toISOString(),
        due,
      );
    },
    register(route) {
      route('GET', '/orders/:id/invoice', ({ params, user }) => {
        const i = db.prepare('SELECT * FROM invoices WHERE order_id = ?').get(Number(params.id));
        check(i && (i.user_id === user.id || user.role === 'admin'), 404, 'invoice not found');
        return [200, json(i)];
      });
      route('GET', '/invoices', ({ user }) => [
        200,
        (user.role === 'admin' ? db.prepare('SELECT * FROM invoices ORDER BY id').all() : db.prepare('SELECT * FROM invoices WHERE user_id = ? ORDER BY id').all(user.id)).map(json),
      ]);
      route('POST', '/invoices/:id/pay', ({ params, user }) => {
        const i = db.prepare('SELECT * FROM invoices WHERE id = ?').get(Number(params.id));
        check(i && (i.user_id === user.id || user.role === 'admin'), 404, 'invoice not found');
        check(i.status === 'open', 409, 'already paid');
        db.prepare("UPDATE invoices SET status = 'paid', paid_at = ? WHERE id = ?").run(now(), i.id);
        publish(db, EVENTS.INVOICE_PAID, i.user_id, i.order_id);
        return [200, json(db.prepare('SELECT * FROM invoices WHERE id = ?').get(i.id))];
      });
    },
  };
}
module.exports = { create };
