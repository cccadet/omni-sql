export interface ConnectOptions {
  /** `grpc://host:port`, `grpc+tcp://host:port` or `grpc+tls://host:port`. */
  endpoint: string;
  username?: string;
  password?: string;
  /** Bearer token used when there is no username. */
  token?: string;
  headers?: Record<string, string>;
  timeoutMs?: number;
}

export declare class FlightCursor {
  /** JSON `{ columns, rows, done }` with at most `maxRows` rows. */
  next(maxRows: number): Promise<string>;
  close(): Promise<void>;
}

export declare class FlightSqlConnection {
  static connect(options: ConnectOptions): Promise<FlightSqlConnection>;
  query(sql: string): Promise<FlightCursor>;
  executeUpdate(sql: string): Promise<number>;
  /** JSON `[{ catalog, schema }]`. */
  schemas(): Promise<string>;
  /** JSON `[{ catalog, schema, name, type, columns? }]`. */
  tables(schema?: string | null): Promise<string>;
}
