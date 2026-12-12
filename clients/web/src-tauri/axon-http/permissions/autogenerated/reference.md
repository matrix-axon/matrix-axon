## Default Permission

Everything the shell's HTTP transport needs: send a request, write its body in chunks (ADR 0149), read or release its body, cancel it, swap in a fresh client after resume, read the connection counters, and tell the `axon-media` scheme which server base its stream tickets belong to, and start the Linux shell's loopback media server (ADR 0139 § 7). Any `http` or `https` URL is reachable (ADR 0127 § 8; narrowing it is issue 893).

#### This default permission set includes the following:

- `allow-send`
- `allow-open-body`
- `allow-write-body`
- `allow-read-body`
- `allow-cancel`
- `allow-drop-body`
- `allow-reset`
- `allow-stats`
- `allow-set-media-stream-base`
- `allow-media-loopback`

## Permission Table

<table>
<tr>
<th>Identifier</th>
<th>Description</th>
</tr>


<tr>
<td>

`axon-http:allow-cancel`

</td>
<td>

Enables the cancel command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`axon-http:deny-cancel`

</td>
<td>

Denies the cancel command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`axon-http:allow-drop-body`

</td>
<td>

Enables the drop_body command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`axon-http:deny-drop-body`

</td>
<td>

Denies the drop_body command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`axon-http:allow-media-loopback`

</td>
<td>

Enables the media_loopback command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`axon-http:deny-media-loopback`

</td>
<td>

Denies the media_loopback command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`axon-http:allow-open-body`

</td>
<td>

Enables the open_body command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`axon-http:deny-open-body`

</td>
<td>

Denies the open_body command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`axon-http:allow-read-body`

</td>
<td>

Enables the read_body command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`axon-http:deny-read-body`

</td>
<td>

Denies the read_body command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`axon-http:allow-reset`

</td>
<td>

Enables the reset command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`axon-http:deny-reset`

</td>
<td>

Denies the reset command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`axon-http:allow-send`

</td>
<td>

Enables the send command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`axon-http:deny-send`

</td>
<td>

Denies the send command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`axon-http:allow-set-media-stream-base`

</td>
<td>

Enables the set_media_stream_base command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`axon-http:deny-set-media-stream-base`

</td>
<td>

Denies the set_media_stream_base command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`axon-http:allow-stats`

</td>
<td>

Enables the stats command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`axon-http:deny-stats`

</td>
<td>

Denies the stats command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`axon-http:allow-write-body`

</td>
<td>

Enables the write_body command without any pre-configured scope.

</td>
</tr>

<tr>
<td>

`axon-http:deny-write-body`

</td>
<td>

Denies the write_body command without any pre-configured scope.

</td>
</tr>
</table>
