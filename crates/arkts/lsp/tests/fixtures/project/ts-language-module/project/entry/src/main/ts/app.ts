import { loadConfig } from './config';

const config = loadConfig();
console.info(config.name);