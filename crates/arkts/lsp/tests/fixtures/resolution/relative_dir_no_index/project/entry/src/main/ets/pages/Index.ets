import { helper } from './feature';

@Entry
@Component
struct Index {
  build() {
    Column() {
      Text(helper())
    }
  }
}
