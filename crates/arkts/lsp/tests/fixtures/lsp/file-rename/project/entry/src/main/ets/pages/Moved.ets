import { helper } from '../common/Util';
import { local } from './helpers';

export function moved(): number {
  return helper() + local();
}
