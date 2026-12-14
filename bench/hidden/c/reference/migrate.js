const { open, migrate } = require('./src/shared/db');
const db = open();
const applied = migrate(db);
console.log(applied.length ? `applied ${applied.join(', ')}` : 'nothing to apply');
