export interface User {
  id: number;
  name: string;
}

export class UserStore {
  private users: User[] = [];

  add(user: User): void {
    this.users.push(user);
  }
}