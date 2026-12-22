@ComponentV2
struct V2Page {
  build() {
    Text('v2')
  }
}

@CustomDialog
struct Dialog {
  build() {
    Column() {
      Text('dialog')
    }
  }
}

@Component
struct TransitionPage {
  pageTransition() {
    Column() {
      Text('transition')
    }
  }

  @LocalBuilder
  localItem() {
    Text('local')
  }

  build() {
    Column()
  }
}

@Component
struct CallbackPage {
  private values: number[] = [1, 2]

  build() {
    Column() {
      LazyForEach(this.values, (value: number) => {
        Text('lazy-ui')
      })
      ForEach(this.values, (value: number) => {
        Text('each-ui')
      })
    }
  }
}

@AnimatableExtend(Text)
function animatable(item: Text) {
  .opacity(0.5)
}

function plainContexts() {
  const values: number[] = [1, 2]
  LazyForEach(values, (value: number) => {
    Text('lazy')
  })
  ForEach(values, (value: number) => {
    Text('each')
  })
}
