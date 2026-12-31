/** The TypeScript host's central DB, mailboxes and `ncl` socket, without channels, containers or a gateway. */
import '../../src/channels/index.js';
import '../../src/modules/index.js';
import '../../src/cli/commands/index.js';
import '../../src/cli/delivery-action.js';
import { startCliServer } from '../../src/cli/socket-server.js';
import { CENTRAL_DB_PATH } from '../../src/config.js';
import { initDb } from '../../src/db/connection.js';
import { runMigrations } from '../../src/db/migrations/index.js';

const db = await initDb(CENTRAL_DB_PATH, { role: 'host' });
await runMigrations(db, undefined, { mode: 'auto' });
await startCliServer();
console.log('ready');
