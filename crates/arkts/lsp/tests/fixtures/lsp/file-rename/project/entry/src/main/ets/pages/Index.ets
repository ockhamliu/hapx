import { helper } from '../common/Util';
import { helper as explicit } from '../common/Util.ets';
import { shared } from '../common';
import { local } from './helpers';
export { helper as exported } from '../common/Util';

export function useAll(): number {
  return helper() + explicit() + shared() + local();
}
