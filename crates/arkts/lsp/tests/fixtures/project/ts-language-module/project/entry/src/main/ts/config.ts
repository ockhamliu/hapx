export interface AppConfig {
  name: string;
  endpoints: string[];
}

export function loadConfig(): AppConfig {
  return { name: 'demo', endpoints: ['/api'] };
}