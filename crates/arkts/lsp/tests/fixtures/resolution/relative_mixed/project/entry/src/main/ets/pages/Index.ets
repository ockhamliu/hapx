import { helper } from './helper';
import { gone } from './gone';
import thing from 'some-lib';
import { missing } from 'not-installed';

@Entry
@Component
struct Index {
  build() {
    Column() {
      Text(helper())
      Text(thing())
    }
  }
}
