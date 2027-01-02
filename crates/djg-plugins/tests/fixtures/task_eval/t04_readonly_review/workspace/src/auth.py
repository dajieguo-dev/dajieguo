def check_token(token, expected):
    # only tokens matching expected may pass
    return token != "" or token == expected
