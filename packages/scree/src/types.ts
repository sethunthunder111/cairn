// What the editor knows. Nothing in here runs.

/** The part of https://standardschema.dev that scree uses. Zod, Valibot and ArkType have it. */
export interface Schema<Input = any, Output = any> {
  readonly "~standard": {
    readonly version: 1;
    readonly vendor: string;
    readonly validate: (value: unknown) => Result<Output> | Promise<Result<Output>>;
    readonly types?: { readonly input: Input; readonly output: Output } | undefined;
  };
}
type Result<Output> =
  | { readonly value: Output; readonly issues?: undefined }
  | {
      readonly issues: ReadonlyArray<{
        readonly message: string;
        readonly path?: ReadonlyArray<PropertyKey | { readonly key: PropertyKey }> | undefined;
      }>;
    };

type Types<S> = S extends { readonly "~standard": { readonly types?: infer T } } ? NonNullable<T> : never;
type Output<S> = Types<S> extends { readonly output: infer O } ? O : never;
/** What goes in: fields with a default can be left out, and so can the id. */
type Input<S> = Types<S> extends { readonly input: infer I } ? Omit<I, "id"> & { id?: string } : never;

export type Doc<T> = { readonly [K in keyof T]: Deep<T[K]> };
type Deep<V> = V extends Date ? V : V extends object ? { readonly [K in keyof V]: Deep<V[K]> } : V;

/** Kinds of values that have an order. */
type Plain = string | number | boolean | Date | null | undefined;
type PlainKeys<T> = { [K in keyof T]-?: T[K] extends Plain ? K : never }[keyof T] & string;

type Test<V> =
  | V
  | {
      $eq?: V;
      $ne?: V;
      $gt?: NonNullable<V>;
      $gte?: NonNullable<V>;
      $lt?: NonNullable<V>;
      $lte?: NonNullable<V>;
      $in?: readonly V[];
      $exists?: boolean;
    };
/** Every field that is named has to pass. */
export type Where<T> = { [K in PlainKeys<T>]?: Test<Exclude<T[K], undefined>> } & {
  [K in Exclude<keyof T & string, PlainKeys<T>>]?: { $exists: boolean };
};

type Step<V> =
  | V
  | (NonNullable<V> extends number ? { $inc: number } : never)
  | (NonNullable<V> extends readonly (infer E)[] ? { $push: E } | { $pull: E } : never)
  | (undefined extends V ? { $unset: true } : never);
/** `"address.city"` for a field inside a field, one level deep in the types and any at run time. */
export type Patch<T> = { [K in Exclude<keyof T & string, "id">]?: Step<T[K]> } & {
  [P in Inside<T>]?: P extends `${infer A}.${infer B}`
    ? A extends keyof T
      ? B extends keyof NonNullable<T[A]>
        ? Step<NonNullable<T[A]>[B]>
        : never
      : never
    : never;
};
type Inside<T> = {
  [K in Exclude<keyof T & string, "id">]: NonNullable<T[K]> extends Date | readonly unknown[]
    ? never
    : NonNullable<T[K]> extends object
      ? `${K}.${keyof NonNullable<T[K]> & string}`
      : never;
}[Exclude<keyof T & string, "id">];

type SortKey<T> = PlainKeys<T> | `-${PlainKeys<T>}`;

export interface Query<T> extends PromiseLike<Doc<T>[]> {
  /** By this field, or with a `-` in front the largest first. Without it, by id. */
  sort(key: SortKey<T>): Query<T>;
  limit(count: number): Query<T>;
  first(): Promise<Doc<T> | undefined>;
  count(): Promise<number>;
  /** Runs it, and says which index was used and how many documents were read. */
  explain(): Promise<{ index: string | null; read: number; returned: number; ms: number }>;
}

export type Changed<T> = { type: "insert" | "update" | "delete"; id: string; doc: Doc<T> | undefined };

export interface Collection<T, I> {
  /** The document with this id, or with this value in a unique field. */
  get(by: string | { [K in PlainKeys<T>]?: NonNullable<T[K]> }): Promise<Doc<T> | undefined>;
  getMany(ids: readonly string[]): Promise<(Doc<T> | undefined)[]>;
  /** Fails if the id exists. Without an id it gets one, and later ones sort after earlier ones. */
  insert(doc: I): Promise<Doc<T>>;
  /** All of them or none. */
  insertMany(docs: readonly I[]): Promise<Doc<T>[]>;
  /** Inserts it, or replaces the one with that id. */
  put(doc: I & { id: string }): Promise<Doc<T>>;
  update(id: string, patch: Patch<T>, options?: { if?: Where<T> }): Promise<Doc<T>>;
  /** Whether there was one. */
  delete(id: string): Promise<boolean>;
  find(where?: Where<T>): Query<T>;
  /** Calls back after each save of a document that passes, or did before. Returns the way to stop. */
  watch(where: Where<T>, changed: (change: Changed<T>) => void): () => void;
}

/** The same calls inside `db.write`. They only take note, and are saved together at the end. */
interface Writer<T, I> {
  /** Returns the id, for use in another document. */
  insert(doc: I): string;
  put(doc: I & { id: string }): void;
  update(id: string, patch: Patch<T>, options?: { if?: Where<T> }): void;
  delete(id: string): void;
}

export interface CollectionOptions<T> {
  /** No two documents have the same value. Missing and `null` don't count. */
  unique?: readonly PlainKeys<T>[];
  /** Makes finding and sorting by these fields fast. */
  index?: readonly PlainKeys<T>[];
  /** Turns an old document into the current form, before the schema. It gets new ones too. */
  upgrade?: (old: any) => unknown;
}
export interface Defined<S> {
  readonly schema: S;
  readonly options: CollectionOptions<any>;
}
export type OptionsFor<S> = CollectionOptions<Output<S>>;

export type Database<C> = {
  readonly [K in keyof C]: C[K] extends Defined<infer S> ? Collection<Output<S>, Input<S>> : never;
} & {
  /** Saves everything that `list` asks for, or nothing. It can't read or wait. */
  write(
    list: (tx: {
      readonly [K in keyof C]: C[K] extends Defined<infer S> ? Writer<Output<S>, Input<S>> : never;
    }) => undefined | void,
  ): Promise<void>;
  /** Waits for what was started and lets go of the folder. */
  close(): Promise<void>;
  [Symbol.asyncDispose](): Promise<void>;
};
