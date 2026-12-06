import { scoped } from '@scope/pkg';

@Entry
@Component
struct Index {
  build() {
    Column() {
      Text(scoped())
    }
  }
}
