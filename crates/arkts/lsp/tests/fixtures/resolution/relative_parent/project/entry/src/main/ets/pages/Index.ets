import { helper } from '../helper';

@Entry
@Component
struct Index {
  build() {
    Column() {
      Text(helper())
    }
  }
}
