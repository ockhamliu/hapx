import { util } from './util';

@Entry
@Component
struct Index {
  build() {
    Column() {
      Text(util())
    }
  }
}
