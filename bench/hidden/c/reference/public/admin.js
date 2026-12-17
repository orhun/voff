const token = localStorage.getItem('token') || '';
const get = (path) => fetch(path, { headers: { authorization: `Bearer ${token}` } }).then((r) => r.json());
get('/admin/api/jobs').then((jobs) => (document.getElementById('admin-jobs').textContent = `${jobs.length} jobs`));
get('/products').then((products) => (document.getElementById('admin-products').textContent = `${products.length} products`));
get('/orders').then((orders) => (document.getElementById('admin-orders').textContent = `${orders.length} orders`));
