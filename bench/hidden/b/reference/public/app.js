let token = '';
const form = (id) => document.getElementById(id);
const json = (f) => Object.fromEntries(new FormData(f));
async function api(method, path, body) {
  const response = await fetch(path, { method, headers: { 'content-type': 'application/json', authorization: `Bearer ${token}` }, body: body && JSON.stringify(body) });
  return response.status === 204 ? null : response.json();
}
async function refresh() {
  const projects = await api('GET', '/projects');
  form('project-list').innerHTML = projects.map((p) => `<li>${p.name}</li>`).join('');
}
form('register-form').onsubmit = async (e) => { e.preventDefault(); await api('POST', '/auth/register', json(e.target)); };
form('login-form').onsubmit = async (e) => { e.preventDefault(); token = (await api('POST', '/auth/login', json(e.target))).token; refresh(); };
form('project-form').onsubmit = async (e) => { e.preventDefault(); await api('POST', '/projects', json(e.target)); refresh(); };
